use {
	gpui::{AssetSource, Result, SharedString},
	std::borrow::Cow,
};

gpui_kit_assets::icon_assets!(
	GitIcons,
	[
		Archive,
		ArchiveRestore,
		ArrowDownLeft,
		ArrowDownToLine,
		ArrowLeftRight,
		ArrowUpFromLine,
		ArrowUpRight,
		AtSign,
		Bookmark,
		Calendar,
		CircleDashed,
		CircleDashedCheck,
		CloudDownload,
		Combine,
		FolderGit2,
		FolderInput,
		FolderPlus,
		FolderX,
		GitBranch,
		GitCommitHorizontal,
		GitMerge,
		Hash,
		Image,
		ImageOff,
		KeyRound,
		Layers,
		List,
		Lock,
		Monitor,
		Package,
		Pencil,
		RotateCcwClock,
		Scissors,
		ScrollText,
		Server,
		SquareFunction,
		Tag,
		TextQuote,
		Users
	]
);

/// the icons the app draws: the component library's own set plus the few git ones it leaves out
pub struct Assets;

impl Assets {
	/// the name under which the app's own icon is drawn
	pub const APP_ICON: &str = "icon.png";
}

impl AssetSource for Assets {
	fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
		if path == Self::APP_ICON {
			let icon = include_bytes!("../../assets/icon.png");
			return Ok(Some(Cow::Borrowed(icon)));
		}
		match GitIcons.load(path)? {
			Some(icon) => Ok(Some(icon)),
			None => gpui_kit_assets::Assets.load(path),
		}
	}

	fn list(&self, path: &str) -> Result<Vec<SharedString>> {
		let mut paths = gpui_kit_assets::Assets.list(path)?;
		paths.extend(GitIcons.list(path)?);
		Ok(paths)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Assets,
		gpui::AssetSource,
		gpui_kit_assets::IconName,
		std::{borrow::Cow, collections::BTreeSet, fs, path::Path},
	};

	/// every icon that the code in a folder names
	fn named_in(folder: &Path) -> BTreeSet<String> {
		let entries = fs::read_dir(folder).expect("a readable folder");
		let paths = entries.map(|entry| entry.expect("an entry").path());
		paths
			.flat_map(|path| match path.is_dir() {
				true => named_in(&path),
				false => {
					let code = fs::read_to_string(path).expect("readable code");
					let named = code.split("IconName::").skip(1).map(|rest| {
						let end = rest.find(|letter: char| !letter.is_alphanumeric());
						String::from(&rest[..end.unwrap_or(rest.len())])
					});
					named.collect::<BTreeSet<_>>()
				}
			})
			.collect()
	}

	#[test]
	fn load_test_every_icon_that_the_code_names_can_be_drawn() {
		let named = named_in(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
		assert!(named.contains("ScrollText"), "{named:?}");
		// one that is not in the app is left out on screen without a word
		let missing = IconName::ALL
			.iter()
			.filter(|icon| named.contains(&format!("{icon:?}")))
			// one that is read from the disk is owned, and only there on the computer that built the app
			.filter(|icon| !matches!(Assets.load(&icon.path()), Ok(Some(Cow::Borrowed(_)))))
			.collect::<Vec<_>>();
		assert!(missing.is_empty(), "{missing:?}");
	}
}
