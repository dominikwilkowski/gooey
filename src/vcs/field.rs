use std::{
	ffi::{OsStr, OsString},
	os::unix::ffi::OsStrExt,
};

/// the small pieces that every parser of git's output reads the same way
pub struct Field;

impl Field {
	/// a hash of any length, because sha-256 repositories have longer ones
	pub fn hash(bytes: &[u8]) -> Option<String> {
		let is_hash = !bytes.is_empty() && bytes.iter().all(u8::is_ascii_hexdigit);
		is_hash.then(|| String::from_utf8_lossy(bytes).into_owned())
	}

	/// a file mode as git writes it: six digits, such as 100644 for a file and 120000 for a link
	pub fn mode(bytes: &[u8]) -> Option<String> {
		let is_mode = bytes.len() == 6 && bytes.iter().all(u8::is_ascii_digit);
		is_mode.then(|| String::from_utf8_lossy(bytes).into_owned())
	}

	pub fn number(digits: &[u8]) -> Option<usize> {
		// rust would also take a plus sign, which git never writes
		if !digits.iter().all(u8::is_ascii_digit) {
			return None;
		}
		str::from_utf8(digits).ok()?.parse().ok()
	}

	/// a moment in seconds since 1970, and nothing where git holds no readable date, which is no reason not to
	/// show the rest of a commit
	pub fn seconds(digits: &[u8]) -> Option<i64> {
		Self::number(digits).and_then(|seconds| i64::try_from(seconds).ok())
	}

	/// a branch, tag or remote name, kept as bytes because git does not promise valid text
	pub fn name(bytes: &[u8]) -> Option<OsString> {
		(!bytes.is_empty()).then(|| OsStr::from_bytes(bytes).to_os_string())
	}

	/// a path as git writes it in a diff header: plain, or in quotes with escapes when it holds unusual bytes
	pub fn path(written: &[u8]) -> Option<Vec<u8>> {
		let Some(quoted) = written.strip_prefix(b"\"").and_then(|rest| rest.strip_suffix(b"\"")) else {
			return Some(written.to_vec());
		};
		let mut path = Vec::with_capacity(quoted.len());
		let mut bytes = quoted.iter().copied();
		while let Some(byte) = bytes.next() {
			if byte != b'\\' {
				path.push(byte);
				continue;
			}
			path.push(match bytes.next()? {
				b'a' => 0x07,
				b'b' => 0x08,
				b't' => b'\t',
				b'n' => b'\n',
				b'v' => 0x0B,
				b'f' => 0x0C,
				b'r' => b'\r',
				b'"' => b'"',
				b'\\' => b'\\',
				// any other byte comes as three octal digits
				first @ b'0'..=b'3' => {
					let digit = |byte: Option<u8>| byte.filter(|byte| (b'0'..=b'7').contains(byte)).map(|byte| byte - b'0');
					(first - b'0') * 64 + digit(bytes.next())? * 8 + digit(bytes.next())?
				}
				_ => return None,
			});
		}
		Some(path)
	}

	/// a path as it stands in a diff header, where only a name that would break its line is in quotes
	pub fn written(path: &[u8]) -> Vec<u8> {
		if !path.iter().any(|byte| byte.is_ascii_control() || matches!(byte, b'"' | b'\\')) {
			return path.to_vec();
		}
		let bytes = path.iter().flat_map(|byte| match byte {
			b'"' | b'\\' => vec![b'\\', *byte],
			byte if byte.is_ascii_control() => format!("\\{byte:03o}").into_bytes(),
			byte => vec![*byte],
		});
		[&b"\""[..], &bytes.collect::<Vec<_>>(), b"\""].concat()
	}

	pub fn split_once<'text>(text: &'text [u8], separator: &[u8]) -> Option<(&'text [u8], &'text [u8])> {
		let position = text.windows(separator.len()).position(|window| window == separator)?;
		Some((&text[..position], &text[position + separator.len()..]))
	}

	/// what follows the section in the name of a setting, as the name of a remote, a branch or a submodule and the
	/// last part
	/// such a name can hold dots, and the last part can't
	pub fn split_setting(rest: &[u8]) -> Option<(&[u8], &[u8])> {
		let dot = rest.iter().rposition(|byte| *byte == b'.')?;
		Some((&rest[..dot], &rest[dot + 1..]))
	}
}

#[cfg(test)]
mod tests {
	use {super::Field, crate::sandbox::Random};

	#[test]
	fn path_test_plain_and_quoted_names() {
		for (written, expected) in [
			(&b"plain/name with space"[..], Some(&b"plain/name with space"[..])),
			(b"\"tab\\there\"", Some(b"tab\there")),
			(b"\"line\\nbreak and \\\"quote\\\" and back\\\\slash\"", Some(b"line\nbreak and \"quote\" and back\\slash")),
			(b"\"caf\\303\\251 \\377\\001\"", Some(b"caf\xC3\xA9 \xFF\x01")),
			(b"\"bell\\a back\\b feed\\f tab\\v return\\r\"", Some(b"bell\x07 back\x08 feed\x0C tab\x0B return\r")),
			(b"\"\"", Some(b"")),
			(b"\"unfinished\\\"", None),
			(b"\"unknown \\q\"", None),
			(b"\"short octal \\12\"", None),
			(b"\"too large \\777\"", None),
			(b"\"not octal \\389\"", None),
		] {
			assert_eq!(Field::path(written).as_deref(), expected, "{}", String::from_utf8_lossy(written));
		}
	}

	#[test]
	fn path_test_random_names_never_panic() {
		let mut random = Random(53);
		for _ in 0..5000 {
			let length = random.next() as usize % 30;
			Field::path(&random.bytes(b"\"\\0123789abnt \xFF", length));
		}
	}

	#[test]
	fn written_test_comes_back_whole_and_stays_on_one_line() {
		for plain in [&b"plain/name with space"[..], b"caf\xC3\xA9", b"-dash", b"a\xFF"] {
			assert_eq!(Field::written(plain), plain);
		}
		let mut random = Random(54);
		for _ in 0..5000 {
			let length = random.next() as usize % 30;
			let name = random.bytes(b"\"\\0123 abnt\n\r\t\x7F\x01\xFF", length);
			let written = Field::written(&name);
			assert!(!written.contains(&b'\n'), "{name:?}");
			assert_eq!(Field::path(&written), Some(name));
		}
	}

	#[test]
	fn hash_number_and_name_test_values_that_are_not_what_they_claim() {
		assert_eq!(Field::hash(b"0123abcdef").as_deref(), Some("0123abcdef"));
		for wrong in [&b""[..], b"xyz", b"12 34", b"-1"] {
			assert_eq!(Field::hash(wrong), None);
		}
		assert_eq!(Field::number(b"42"), Some(42));
		for wrong in [&b""[..], b"-1", b"+1", b"1 ", b"99999999999999999999999", b"\xFF"] {
			assert_eq!(Field::number(wrong), None);
		}
		assert_eq!(Field::name(b""), None);
		assert_eq!(Field::split_once(b"a..b..c", b".."), Some((&b"a"[..], &b"b..c"[..])));
		assert_eq!(Field::split_once(b"abc", b".."), None);
	}
}
