use std::fmt::{self, Display, Formatter};

/// what the signature of a commit is worth
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signature {
	/// good, and made with a key that the allowed signers name or that gpg trusts
	Verified,
	/// good, and made with the key that github signs the commits with that it makes itself, which the app holds
	GitHub,
	/// good, and made with the key that github signed with until it replaced it in 2024
	OldGitHub,
	/// there, but its key is in no keyring of mine, or gpg can't check its kind, so nothing is known about it
	KeyMissing,
	/// good, but it or its key has expired
	Expired,
	/// there, and good as far as it could be checked, but nothing says whose key made it, or nothing could
	/// check it at all
	Unverified,
	/// there, but the repository shows another commit in the place of the one that is signed
	Replaced,
	/// not made over this commit, or made with a key that was revoked
	Bad,
	Unsigned,
}

/// what the signature of a commit is worth, and who made it with which key as far as git can say it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedBy {
	pub signature: Signature,
	/// whose key it is as the allowed signers or gpg say it, and empty where they name nobody
	pub person: String,
	/// what openssh shows to tell keys apart, and empty where the check did not get as far as the key
	pub key: String,
}

impl Display for SignedBy {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		// where nothing vouches for a key, its name is only what it calls itself, which anybody can call a key of
		// their own, so the words never say that this person signed
		let person = &self.person;
		match self.signature {
			Signature::Verified => write!(formatter, "Verified, signed by {person}"),
			// never the name of the author, who may be anybody that pressed a button there
			Signature::GitHub => formatter.write_str("Verified, signed by GitHub"),
			Signature::OldGitHub => formatter.write_str(
				"Not verified. Signed with the key GitHub used until January 2024. GitHub replaced it because the private key may have leaked",
			),
			Signature::Replaced => formatter.write_str(
				"Not verified. A replace ref shows another commit here, not the one that was signed",
			),
			Signature::KeyMissing => formatter.write_str(
				"Not verified. The key that signed this isn't on this Mac, or GPG can't check this kind of signature",
			),
			Signature::Expired => write!(
				formatter,
				"Not verified. The signature checks out, but it or its key has expired. The key claims to be {person}"
			),
			Signature::Unverified if self.key.is_empty() => {
				formatter.write_str("Not verified. Git couldn't check this signature")
			}
			// openssh knows a key that nobody named by nothing but its fingerprint
			Signature::Unverified if person.is_empty() => formatter.write_str(
				"Not verified. This key isn't in your allowed signers, or isn't allowed for this commit's date",
			),
			Signature::Unverified => write!(
				formatter,
				"Not verified. The signature checks out, but you haven't confirmed whose key this is. It claims to be {person}"
			),
			Signature::Bad => formatter.write_str(
				"Bad. It doesn't match this commit, or its key was revoked or is trusted for something other than Git",
			),
			Signature::Unsigned => formatter.write_str("Not signed"),
		}
	}
}
