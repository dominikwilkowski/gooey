use {
	super::{
		clearing::Weight,
		image_difference::ImageDifference,
		image_heading::ImageHeading,
		message_images::{MessageImages, Undrawn},
		open_menu::ContextMenu,
	},
	crate::vcs::{Body, Failure, FileDiff, Repository, Version, VersionContent, Versions},
	gpui::{
		AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Image, ImageFormat, ParentElement, Pixels, RenderImage,
		SharedString, Stateful, Styled, SvgRenderer, Window, checkerboard, div, img, prelude::*, px,
	},
	gpui_component::{ActiveTheme, Selectable, Sizable, button::Button, h_flex, menu::PopupMenuItem},
	std::{
		path::Path,
		sync::{Arc, atomic::AtomicU64},
	},
};

/// a changed file that can turn out to be an image once its versions are read
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImageChange {
	pub versions: Versions,
	/// whether the name says that it is an image, and then something is said about it whatever it holds
	pub is_named: bool,
}

/// a changed image: the old one on the left and the new one on the right
pub(super) struct ChangedImage {
	old: Option<Side>,
	new: Option<Side>,
	/// what shows in place of both while the button difference is on
	difference: Option<ImageDifference>,
}

/// one version of a changed image
pub(super) struct Side {
	view: View,
	/// how large the file is, where that is known
	bytes: Option<u64>,
}

enum View {
	Image {
		drawn: Arc<RenderImage>,
		/// what goes into the clipboard, which is a png for an svg
		file: Arc<Image>,
	},
	Unseen(Unseen),
}

/// why there is nothing to see of a version
#[derive(Debug, PartialEq, Eq)]
enum Unseen {
	NoImage,
	/// a small text that git lfs keeps in place of a large file
	Pointer,
	Undrawn(Undrawn),
	/// larger than any file that is read, so nobody knows what it holds
	Unread,
	Failed(Failure),
}

impl From<&Unseen> for SharedString {
	fn from(unseen: &Unseen) -> Self {
		Self::from(match unseen {
			Unseen::NoImage => "This file is named like an image, but it isn't one",
			Unseen::Pointer => "This is a Git LFS pointer, not the image itself",
			Unseen::Undrawn(Undrawn::TooLarge) | Unseen::Unread => "This image is too large to show",
			Unseen::Undrawn(Undrawn::NoRoom { .. }) => "There's no room for this image until others are off screen",
			Unseen::Undrawn(Undrawn::Damaged) => "This image can't be shown. It may be damaged",
			Unseen::Failed(error) => return Self::from(error.to_string()),
		})
	}
}

impl ImageChange {
	/// how many pixels all images in sight have together, which is enough for two versions of any image that shows
	pub const MOST_PIXELS: u64 = 2 * MessageImages::MOST_PIXELS;
	const ENDINGS: [&'static str; 10] = ["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "tif", "tiff", "ico"];
	/// how git ends the line about a link or a submodule, which is no image whatever its name is
	const NO_FILES: [&'static [u8]; 2] = [b" 120000", b" 160000"];

	/// what a diff says about a file whose content can be an image, with the path of the file where its new version
	/// is in the working tree
	pub fn of(diff: &FileDiff, on_disk: Option<&Path>) -> Option<Self> {
		let is_named = Self::is_named(diff) || on_disk.is_some_and(Self::names_an_image);
		let header = || diff.header.split(|byte| *byte == b'\n');
		let is_file = || Self::is_about_files(diff);
		let is_wanted = match diff.body {
			Body::Binary => true,
			// nobody has looked into a large file that git doesn't track
			Body::TooLarge if on_disk.is_some() && diff.new_path.is_none() => is_file(),
			// a text is only read as a whole where it can be worth it
			Body::Text(_) | Body::TooLarge => is_named && is_file(),
			Body::Conflict(_) => false,
		};
		let versions = match on_disk {
			Some(path) => Versions::unstaged(diff, path),
			None => Versions::stored(diff),
		};
		let mut versions = versions.filter(|_| is_wanted)?;
		// a submodule that took the place of an image, or the other way around, is no file of this repository
		if header().any(|line| line == b"deleted file mode 160000") {
			versions.old = None;
		}
		if header().any(|line| line == b"new file mode 160000") {
			versions.new = None;
		}
		Some(Self { versions, is_named })
	}

	/// whether a diff is about the content of files, and not about a link or a submodule
	pub fn is_about_files(diff: &FileDiff) -> bool {
		let mut header = diff.header.split(|byte| *byte == b'\n');
		!header.any(|line| Self::NO_FILES.iter().any(|end| line.ends_with(end)))
	}

	/// whether the file has the name of an image on either side of a diff
	pub fn is_named(diff: &FileDiff) -> bool {
		let names = [&diff.old_path, &diff.new_path].into_iter().flatten();
		names.into_iter().any(|name| Self::names_an_image(name))
	}

	pub fn names_an_image(path: &Path) -> bool {
		path.extension().is_some_and(|ending| {
			let mut endings = Self::ENDINGS.iter();
			endings.any(|known| ending.eq_ignore_ascii_case(known))
		})
	}

	/// both versions, which have this many pixels together at most, and nothing for a file that is no image and
	/// doesn't claim to be one
	/// a file that could not be read counts as an image, because nobody knows what it holds
	pub async fn read(&self, repository: &Repository, renderer: SvgRenderer, pixels: u64) -> Option<ChangedImage> {
		let left = AtomicU64::new(pixels);
		let side = async |version: &Option<Version>| {
			let content = repository.content(version.as_ref()?).await;
			Some(Side::of(content, self.is_named, repository, renderer.clone(), &left).await)
		};
		let image =
			ChangedImage { old: side(&self.versions.old).await, new: side(&self.versions.new).await, difference: None };
		let can_be_image = self.is_named || image.has_failed();
		let is_image = can_be_image || image.sides().any(|(_, side)| side.is_image());
		is_image.then_some(image)
	}
}

impl Side {
	/// how the file begins that git lfs puts in place of a large one
	const POINTER: &'static [u8] = b"version https://git-lfs.github.com/spec/";
	/// the tallest that an image is drawn
	const HEIGHT: f32 = 400.;
	/// two versions that don't have this much room each stand one above the other
	const WIDTH: Pixels = px(180.);

	async fn of(
		content: Result<VersionContent, Failure>,
		is_named: bool,
		repository: &Repository,
		renderer: SvgRenderer,
		left: &AtomicU64,
	) -> Self {
		let bytes = match content {
			Ok(VersionContent::Bytes(bytes)) => bytes,
			Ok(VersionContent::TooLarge(bytes)) => {
				return Self { view: View::Unseen(Unseen::Unread), bytes: Some(bytes) };
			}
			Err(error) => {
				return Self { view: View::Unseen(Unseen::Failed(error)), bytes: None };
			}
		};
		let length = bytes.len() as u64;
		let has_a_drawing = || bytes.windows(4).any(|part| part == b"<svg" || part == b":svg");
		let view = match ImageHeading::format(&bytes) {
			_ if bytes.starts_with(Self::POINTER) => View::Unseen(Unseen::Pointer),
			None => View::Unseen(Unseen::NoImage),
			// every xml begins like an svg, and a page can have a drawing in it
			Some(ImageFormat::Svg) if !is_named || !has_a_drawing() => View::Unseen(Unseen::NoImage),
			Some(format) => {
				let image = Image::from_bytes(format, bytes);
				match MessageImages::draw(repository, image, renderer, left).await {
					Ok((file, drawn)) => View::Image { drawn, file },
					Err(undrawn) => View::Unseen(Unseen::Undrawn(undrawn)),
				}
			}
		};
		Self { view, bytes: Some(length) }
	}

	fn is_image(&self) -> bool {
		matches!(self.view, View::Image { .. } | View::Unseen(Unseen::Undrawn(_)))
	}

	/// the size in pixels and the size of the file, as far as they are known
	fn caption(&self) -> String {
		let pixels = match &self.view {
			View::Image { drawn, .. } => {
				let size = drawn.size(0);
				Some(format!("{} \u{d7} {} pixels", size.width.0, size.height.0))
			}
			View::Unseen(_) => None,
		};
		let bytes = self.bytes.map(|bytes| Weight(bytes).to_string());
		let parts = pixels.into_iter().chain(bytes);
		parts.collect::<Vec<_>>().join(", ")
	}

	fn render(&self, name: &'static str, cx: &App) -> Div {
		let view = match &self.view {
			View::Image { drawn, file } => {
				let file = Arc::clone(file);
				let image = Self::picture(name, drawn, cx).context_menu(move |menu, _, _| {
					let file = Arc::clone(&file);
					menu.item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
						cx.write_to_clipboard(ClipboardItem::new_image(&file));
					}))
				});
				image.into_any_element()
			}
			View::Unseen(unseen) => Self::words(SharedString::from(unseen)),
		};
		Self::column(name, view, self.caption(), cx)
	}

	/// a picture on a checkered ground, with a point for each pixel or less where it would not fit
	pub fn picture(name: impl Into<SharedString>, drawn: &Arc<RenderImage>, cx: &App) -> Stateful<Div> {
		let name = name.into();
		let [width, height] = {
			let size = drawn.size(0);
			[size.width, size.height].map(|side| u32::from(side) as f32)
		};
		let scale = (Self::HEIGHT / height).min(1.);
		let [width, height] = [width, height].map(|side| (side * scale).max(1.));
		let theme = cx.theme();
		let frame = div().absolute().inset(px(-1.)).border_1();
		div()
			.id(name.clone())
			.debug_selector(move || format!("image {name}"))
			.relative()
			.mx_auto()
			.w(px(width))
			.max_w_full()
			.min_h(px(1.))
			.aspect_ratio(width / height)
			.bg(checkerboard(theme.muted_foreground.opacity(0.25), 8.))
			.child(img(Arc::clone(drawn)).id("pixels").size_full())
			.child(frame.border_color(theme.border))
	}

	fn words(words: impl Into<SharedString>) -> AnyElement {
		div().py_4().child(words.into()).into_any_element()
	}

	/// a picture or the words in its place, with a small line above it and one below
	fn column(heading: &'static str, view: AnyElement, caption: String, cx: &App) -> Div {
		let small = || div().text_xs().text_color(cx.theme().muted_foreground);
		// no column of a flexbox, which keeps the full height of an image free where the pane is too narrow for it
		div()
			.debug_selector(|| format!("side {heading}"))
			.flex_1()
			.min_w(Self::WIDTH)
			.text_center()
			.child(small().pb_2().child(heading))
			.child(view)
			.child(small().pt_2().child(caption))
	}
}

impl ChangedImage {
	fn sides(&self) -> impl Iterator<Item = (&'static str, &Side)> {
		let sides = [("Old", &self.old), ("New", &self.new)].into_iter();
		sides.filter_map(|(name, side)| Some((name, side.as_ref()?)))
	}

	/// whether a version could not be read, which can be otherwise the next time
	pub fn has_failed(&self) -> bool {
		let mut sides = self.sides();
		sides.any(|(_, side)| matches!(side.view, View::Unseen(Unseen::Failed(_))))
	}

	/// whether a version that had no room shows once this many pixels are free
	pub fn would_fit(&self, room: u64) -> bool {
		self
			.sides()
			.any(|(_, side)| matches!(side.view, View::Unseen(Unseen::Undrawn(Undrawn::NoRoom { needed })) if needed <= room))
	}

	/// how many pixels both versions and the picture of their difference hold in memory
	pub fn pixels(&self) -> u64 {
		let pixels = self.sides().map(|(_, side)| match &side.view {
			View::Image { drawn, .. } => MessageImages::pixels(drawn),
			View::Unseen(_) => 0,
		});
		let difference = self.difference.as_ref();
		pixels.sum::<u64>() + difference.map_or(0, ImageDifference::pixels)
	}

	/// both versions as they are drawn, which only an image has that shows before and after its change
	fn pictures(&self) -> Option<[&Arc<RenderImage>; 2]> {
		let [old, new] = [&self.old, &self.new].map(|side| match &side.as_ref()?.view {
			View::Image { drawn, .. } => Some(drawn),
			View::Unseen(_) => None,
		});
		Some([old?, new?])
	}

	/// what the button difference does: one picture of what differs in place of both versions, for which this many
	/// pixels are free, or both versions again
	pub fn toggle_difference<Owner: 'static>(&mut self, room: u64, cx: &mut Context<Owner>) {
		self.difference = match (self.difference.take(), self.pictures()) {
			(None, Some([old, new])) => Some(ImageDifference::of(old, new, room, cx)),
			_ => None,
		};
		cx.notify();
	}

	/// both versions beside each other, or one above the other in a narrow pane, as tall as they are
	/// an image that shows in both has the button above them, and both stay until their difference is worked out
	pub fn render(&self, toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static, cx: &App) -> Div {
		let difference = self.difference.as_ref();
		let shown = match difference.and_then(ImageDifference::picture) {
			Some(Ok(picture)) => {
				let view = Side::picture("Difference", picture, cx).into_any_element();
				let heading = "Black where both are the same";
				vec![Side::column(heading, view, String::new(), cx)]
			}
			// the words alone, which have neither a version to name nor a size to say
			Some(Err(unmade)) => {
				let words = Side::words(unmade.to_string());
				vec![div().flex_1().text_center().child(words)]
			}
			None => {
				let sides = self.sides().map(|(name, side)| side.render(name, cx));
				sides.collect()
			}
		};
		let button = self.pictures().map(|_| {
			let button = Button::new("difference").label("Difference").small();
			let button = button.debug_selector(|| String::from("difference"));
			let button = button.selected(difference.is_some()).on_click(toggle);
			h_flex().justify_center().pt_3().child(button)
		});
		let images = h_flex()
			.debug_selector(|| String::from("images"))
			.w_full()
			.flex_wrap()
			.items_start()
			.gap_4()
			.p_3()
			.children(shown);
		div().children(button).child(images)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ChangedImage, ImageChange, ImageDifference, ImageHeading, Side, Unseen, View},
		crate::{command::Passage, git::Side as DiffSide, sandbox::Sandbox, vcs::FileDiff},
		gpui::{
			Bounds, Context, Entity, Image, IntoElement, Modifiers, ParentElement, Pixels, Render, SharedString, Styled,
			SvgRenderer, TestAppContext, VisualTestContext, Window, div, px,
		},
		gpui_component::v_flex,
		std::{
			ffi::OsStr,
			fs::{self, File},
			path::Path,
			sync::Arc,
		},
	};

	impl ImageChange {
		fn seen(&self, sandbox: &Sandbox, folder: &Path) -> Option<ChangedImage> {
			let renderer = SvgRenderer::new(Arc::new(()));
			let repository = sandbox.open(folder).into();
			smol::block_on(self.read(&repository, renderer, Self::MOST_PIXELS))
		}

		/// a file that git doesn't track, as it shows in the working copy
		fn untracked(sandbox: &Sandbox, folder: &Path, name: &str) -> Option<Vec<String>> {
			let path = Path::new(name);
			let diff = smol::block_on(sandbox.open(folder).untracked_diff(path));
			let change = Self::of(&diff.expect("a diff"), Some(path))?;
			Some(change.seen(sandbox, folder)?.words())
		}
	}

	impl ChangedImage {
		/// what is said about each version, where an image that shows is only its size
		pub fn words(&self) -> Vec<String> {
			let words = self.sides().map(|(name, side)| match &side.view {
				View::Image { .. } => format!("{name}: {}", side.caption()),
				View::Unseen(unseen) => {
					format!("{name}: {} ({})", SharedString::from(unseen), side.caption())
				}
			});
			words.collect()
		}
	}

	#[test]
	fn is_named_test_ending_counts_in_any_case_and_a_name_without_one_does_not() {
		for (name, expected) in [
			("a.png", true),
			("a/b.JPEG", true),
			("a.tar.Ico", true),
			("png", false),
			(".png", false),
			("a.png.txt", false),
			("a.png/file", false),
		] {
			assert_eq!(ImageChange::names_an_image(Path::new(name)), expected, "{name}");
		}
	}

	#[test]
	fn read_test_content_decides_and_only_a_name_makes_words_of_what_is_no_image() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("images");
		let write = |name: &str, content: &[u8]| {
			fs::write(folder.join(name), content).expect("written");
		};
		let png = ImageHeading::made(&sandbox, "png", "20", "40");
		let size = png.len();
		assert!((2000..2500).contains(&size), "{size}");
		let small = String::from("New: 40 \u{d7} 20 pixels, 2 KB");
		for name in ["image.png", "no name of one", "wrong.gif"] {
			write(name, &png);
			assert_eq!(ImageChange::untracked(&sandbox, &folder, name), Some(vec![small.clone()]), "{name}");
		}
		let none = "New: This file is named like an image, but it isn't one";
		let damaged = "New: This image can't be shown. It may be damaged";
		let too_large = "New: This image is too large to show";
		let pointer = "New: This is a Git LFS pointer, not the image itself";
		// a heading alone, of an image that would take 4 GB
		let mut huge = png[..16].to_vec();
		huge.extend([0, 0, 0x80, 0, 0, 0, 0x80, 0]);
		let lfs = "version https://git-lfs.github.com/spec/v1\noid sha256:0\nsize 9\n";
		for (name, content, expected) in [
			("text.png", &b"words"[..], format!("{none} (5 bytes)")),
			("one.png", b"1", format!("{none} (1 byte)")),
			("empty.png", b"", format!("{none} (0 bytes)")),
			("binary.png", b"a\0", format!("{none} (2 bytes)")),
			("page.svg", b"<html></html>", format!("{none} (13 bytes)")),
			("half.svg", b"<svg", format!("{damaged} (4 bytes)")),
			("half.png", &png[..size / 3], format!("{damaged} ({} bytes)", size / 3)),
			("huge.png", &huge, format!("{too_large} (24 bytes)")),
			("pointer.jpg", lfs.as_bytes(), format!("{pointer} ({} bytes)", lfs.len())),
		] {
			write(name, content);
			assert_eq!(ImageChange::untracked(&sandbox, &folder, name), Some(vec![expected]), "{name}");
			// without the name nobody asks about a text, and a binary file is only spoken of when it is an image
			let plain = name.replace('.', " ");
			write(&plain, content);
			let is_image = ["half.png", "huge.png"].contains(&name);
			let said = ImageChange::untracked(&sandbox, &folder, &plain);
			assert_eq!(said.is_some(), is_image, "{plain}: {said:?}");
		}
		let large = File::create(folder.join("large.png")).expect("a file");
		large.set_len(Passage::LIMIT as u64 + 1).expect("a size");
		assert_eq!(ImageChange::untracked(&sandbox, &folder, "large.png"), Some(vec![format!("{too_large} (10.5 MB)")]));
		// a file that is gone by the time it is read
		let path = Path::new("image.png");
		let diff = smol::block_on(sandbox.open(&folder).untracked_diff(path)).expect("a diff");
		let change = ImageChange::of(&diff, Some(path)).expect("an image");
		fs::remove_file(folder.join(path)).expect("removed");
		let gone = change.seen(&sandbox, &folder).expect("words").words();
		assert_eq!(gone, ["New: Couldn't read the file: entity not found ()"]);
	}

	#[test]
	fn of_test_image_that_became_a_link_or_moved_and_a_link_that_is_named_like_an_image() {
		let sandbox = Sandbox::new();
		let png = ImageHeading::made(&sandbox, "png", "20", "40");
		let folder = sandbox.committed("images", &[("a.png", &png), ("b.png", &png)]);
		fs::rename(folder.join("b.png"), folder.join("c.png")).expect("moved");
		std::os::unix::fs::symlink("a.png", folder.join("link.png")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=changed"]);
		let repository = sandbox.open(&folder);
		let of = |commit: &str| -> Vec<FileDiff> {
			smol::block_on(repository.changes_of(OsStr::new(commit), &[])).expect("the changes")
		};
		let changes = of("HEAD");
		assert_eq!(changes.len(), 2);
		// neither the image that only moved nor the link has anything to show side by side
		for diff in &changes {
			assert_eq!(ImageChange::of(diff, None), None, "{diff:?}");
		}
		fs::remove_file(folder.join("a.png")).expect("removed");
		std::os::unix::fs::symlink("c.png", folder.join("a.png")).expect("a link");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=a link"]);
		let change = ImageChange::of(&of("HEAD")[0], None).expect("the old image");
		let words = change.seen(&sandbox, &folder).expect("words").words();
		let old = "Old: 40 \u{d7} 20 pixels, 2 KB";
		let new = "New: This file is named like an image, but it isn't one (5 bytes)";
		assert_eq!(words, [old, new]);
	}

	#[test]
	fn read_test_both_versions_of_a_staged_and_an_unstaged_image_are_the_ones_of_that_side() {
		let sandbox = Sandbox::new();
		let sizes = ["10", "20", "30"];
		let images = sizes.map(|width| ImageHeading::made(&sandbox, "png", "10", width));
		let folder = sandbox.committed("images", &[("a.png", &images[0])]);
		fs::write(folder.join("a.png"), &images[1]).expect("written");
		sandbox.git(&folder, &["add", "a.png"]);
		fs::write(folder.join("a.png"), &images[2]).expect("written");
		let repository = sandbox.open(&folder);
		let path = Path::new("a.png");
		for (side, on_disk, expected) in
			[(DiffSide::Staged, None, ["Old: 10", "New: 20"]), (DiffSide::Unstaged, Some(path), ["Old: 20", "New: 30"])]
		{
			let diff = Sandbox::shown(&repository, side, "a.png");
			let change = ImageChange::of(&diff, on_disk).expect("an image");
			let words = change.seen(&sandbox, &folder).expect("an image").words();
			for (said, expected) in words.iter().zip(expected) {
				assert!(said.starts_with(&format!("{expected} \u{d7} 10 ")), "{words:?}");
			}
		}
		// what an image holds is in no file of the log
		assert!(!sandbox.log_holds(b"IHDR"));
	}

	#[test]
	fn read_test_second_version_does_not_take_more_pixels_than_the_first_one_left() {
		let sandbox = Sandbox::new();
		let png = ImageHeading::made(&sandbox, "png", "10", "10");
		let folder = sandbox.committed("images", &[("a.png", &png)]);
		let larger = ImageHeading::made(&sandbox, "png", "20", "10");
		fs::write(folder.join("a.png"), larger).expect("written");
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, DiffSide::Unstaged, "a.png");
		let change = ImageChange::of(&diff, Some(Path::new("a.png"))).expect("an image");
		for (left, pixels) in [(300, 300), (299, 100), (99, 0)] {
			let renderer = SvgRenderer::new(Arc::new(()));
			let image = smol::block_on(change.read(&repository.clone().into(), renderer, left));
			assert_eq!(image.expect("an image").pixels(), pixels, "{left}");
		}
	}

	/// a pane of the working copy, where the lines of the file stand below the image
	struct Pane {
		image: ChangedImage,
		width: Pixels,
		/// how many pixels are free for the picture of a difference
		room: u64,
	}

	impl Render for Pane {
		fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
			let toggle = cx.listener(|this, _, _, cx| this.image.toggle_difference(this.room, cx));
			let image = self.image.render(toggle, cx);
			let image = div().flex_shrink_1().min_h_0().child(image);
			v_flex().w(self.width).h(px(1000.)).child(image)
		}
	}

	impl Pane {
		/// where the images of these sizes are drawn in a pane of this width
		fn places(sandbox: &Sandbox, sizes: [Option<(&str, &str)>; 2], width: f32) -> [Option<Bounds<Pixels>>; 3] {
			let folder = sandbox.root();
			let [old, new] = sizes.map(|size| {
				let (width, height) = size?;
				let made = ImageHeading::made(sandbox, "png", height, width);
				fs::write(folder.join("made.png"), made).expect("written");
				let diff = smol::block_on(sandbox.open(folder).untracked_diff("made.png".as_ref()));
				let path = Some(Path::new("made.png"));
				ImageChange::of(&diff.expect("a diff"), path)?.seen(sandbox, folder)?.new
			});
			let mut app = TestAppContext::single();
			app.update(gpui_component::init);
			let image = ChangedImage { old, new, difference: None };
			let (_, cx) = app.add_window_view(|_, _| Self { image, width: px(width), room: 0 });
			cx.run_until_parked();
			["image Old", "image New", "images"].map(|name| cx.debug_bounds(name))
		}

		/// a pane with an image whose versions have these sizes, and nothing to show where a version has none
		fn showing(
			sizes: [Option<(usize, usize)>; 2],
			room: u64,
			app: &mut TestAppContext,
		) -> (Entity<Self>, &mut VisualTestContext) {
			let [old, new] = sizes.map(|size| {
				let view = match size {
					Some((width, height)) => View::Image {
						drawn: ImageDifference::image(width, &vec![[255, 0, 0, 255]; width * height]),
						file: Arc::new(Image::empty()),
					},
					None => View::Unseen(Unseen::Unread),
				};
				Some(Side { view, bytes: None })
			});
			app.update(gpui_component::init);
			let image = ChangedImage { old, new, difference: None };
			let (pane, cx) = app.add_window_view(|_, _| Self { image, width: px(700.), room });
			cx.run_until_parked();
			(pane, cx)
		}

		/// how large the old version, the new one and the picture of their difference are drawn
		fn drawn(cx: &mut VisualTestContext) -> [Option<(f32, f32)>; 3] {
			["image Old", "image New", "image Difference"].map(|name| {
				let size = cx.debug_bounds(name)?.size.map(f32::from);
				Some((size.width.round(), size.height.round()))
			})
		}

		fn press_difference(cx: &mut VisualTestContext) {
			let button = cx.debug_bounds("difference").expect("a button");
			cx.simulate_click(button.center(), Modifiers::none());
			cx.run_until_parked();
		}
	}

	#[test]
	fn render_test_button_stands_above_an_image_that_shows_in_both_versions_and_nowhere_else() {
		let image = Some((40, 20));
		let mut app = TestAppContext::single();
		let (_, cx) = Pane::showing([image, image], 0, &mut app);
		let button = cx.debug_bounds("difference").expect("a button");
		let images = cx.debug_bounds("images").expect("the images");
		assert!(button.bottom() <= images.top(), "{button:?} {images:?}");
		// a version that is too large to show has no pixels to compare
		for sizes in [[image, None], [None, image], [None, None]] {
			let mut app = TestAppContext::single();
			let (pane, cx) = Pane::showing(sizes, u64::MAX, &mut app);
			assert_eq!(cx.debug_bounds("difference"), None, "{sizes:?}");
			let pixels = |cx: &mut VisualTestContext| pane.read_with(cx, |pane, _| pane.image.pixels());
			let held = pixels(cx);
			pane.update(cx, |pane, cx| pane.image.toggle_difference(u64::MAX, cx));
			cx.run_until_parked();
			assert_eq!(pixels(cx), held, "{sizes:?}");
		}
		// a new image and a deleted one
		let mut app = TestAppContext::single();
		let (pane, cx) = Pane::showing([image, image], u64::MAX, &mut app);
		pane.update(cx, |pane, cx| {
			pane.image.old = None;
			cx.notify();
		});
		cx.run_until_parked();
		assert_eq!(cx.debug_bounds("difference"), None);
		assert!(cx.debug_bounds("image New").is_some());
	}

	#[test]
	fn toggle_difference_test_one_picture_takes_the_place_of_both_and_the_next_press_brings_them_back() {
		let mut app = TestAppContext::single();
		let (pane, cx) = Pane::showing([Some((40, 20)), Some((60, 50))], 3000, &mut app);
		let pixels = |cx: &mut VisualTestContext| pane.read_with(cx, |pane, _| pane.image.pixels());
		let both = [Some((40., 20.)), Some((60., 50.)), None];
		assert_eq!((Pane::drawn(cx), pixels(cx)), (both, 3800));
		Pane::press_difference(cx);
		// as large as the larger one in each direction
		let one = [None, None, Some((60., 50.))];
		assert_eq!((Pane::drawn(cx), pixels(cx)), (one, 6800));
		Pane::press_difference(cx);
		assert_eq!((Pane::drawn(cx), pixels(cx)), (both, 3800));
		Pane::press_difference(cx);
		assert_eq!((Pane::drawn(cx), pixels(cx)), (one, 6800));
	}

	#[test]
	fn toggle_difference_test_both_versions_stay_until_the_picture_is_there() {
		let mut app = TestAppContext::single();
		let (pane, cx) = Pane::showing([Some((40, 20)), Some((40, 20))], 800, &mut app);
		pane.update(cx, |pane, cx| pane.image.toggle_difference(800, cx));
		cx.update(|window, cx| window.draw(cx).clear(cx));
		let both = [Some((40., 20.)), Some((40., 20.)), None];
		assert_eq!(Pane::drawn(cx), both);
		// its pixels are taken from the start, so nothing else is read into their room meanwhile
		assert_eq!(pane.read_with(cx, |pane, _| pane.image.pixels()), 2400);
		cx.run_until_parked();
		assert_eq!(Pane::drawn(cx), [None, None, Some((40., 20.))]);
	}

	#[test]
	fn toggle_difference_test_picture_without_room_shows_neither_itself_nor_the_versions() {
		let mut app = TestAppContext::single();
		let (pane, cx) = Pane::showing([Some((40, 20)), Some((60, 50))], 2999, &mut app);
		Pane::press_difference(cx);
		assert_eq!(Pane::drawn(cx), [None; 3]);
		assert_eq!(pane.read_with(cx, |pane, _| pane.image.pixels()), 3800);
		let said = cx.debug_bounds("images").expect("the words").size.height;
		Pane::press_difference(cx);
		assert_eq!(Pane::drawn(cx), [Some((40., 20.)), Some((60., 50.)), None]);
		// the words stand alone, where those about a version have its name above them and a line for its size below
		let mut app = TestAppContext::single();
		let (_, cx) = Pane::showing([None, None], 0, &mut app);
		let versions = cx.debug_bounds("images").expect("the words").size.height;
		assert!(said + px(16.) < versions, "{said:?} {versions:?}");
	}

	#[test]
	fn render_test_old_is_left_of_new_or_above_it_and_neither_is_ever_scaled_up_or_distorted() {
		let sandbox = Sandbox::new();
		let drawn = |place: Bounds<Pixels>| {
			let size = place.size.map(f32::from);
			(size.width.round(), size.height.round())
		};
		let small = [Some(("40", "20")), Some(("60", "30"))];
		let [old, new, _] = Pane::places(&sandbox, small, 700.).map(|place| place.expect("drawn"));
		assert_eq!((drawn(old), drawn(new)), ((40., 20.), (60., 30.)));
		assert!(old.right() < new.left() && old.top() == new.top());
		let [old, new, _] = Pane::places(&sandbox, small, 300.).map(|place| place.expect("drawn"));
		assert_eq!((drawn(old), drawn(new)), ((40., 20.), (60., 30.)));
		assert!(old.bottom() < new.top());
		// too wide for its half, and too tall
		let large = [Some(("1000", "500")), Some(("400", "1600"))];
		let places = Pane::places(&sandbox, large, 700.);
		let [old, new, _] = places.map(|place| drawn(place.expect("drawn")));
		assert!(old.0 > 250. && old.0 < 350., "{old:?}");
		assert!((old.0 - old.1 * 2.).abs() <= 2., "{old:?}");
		assert_eq!(new, (100., Side::HEIGHT));
	}

	#[test]
	fn render_test_new_image_and_deleted_one_stand_alone() {
		let sandbox = Sandbox::new();
		let size = Some(("40", "20"));
		let [old, new, _] = Pane::places(&sandbox, [None, size], 700.);
		assert!(old.is_none() && new.is_some());
		let [old, new, _] = Pane::places(&sandbox, [size, None], 700.);
		assert!(old.is_some() && new.is_none());
	}

	#[test]
	fn render_test_nothing_but_the_words_stands_below_an_image_that_was_scaled_down() {
		let sandbox = Sandbox::new();
		for width in [300., 700.] {
			let places = Pane::places(&sandbox, [Some(("1600", "500")), None], width);
			let [Some(old), None, Some(all)] = places else { panic!("{places:?}") };
			let below = f32::from(all.bottom() - old.bottom());
			assert!((20. ..50.).contains(&below), "{width}: {below}");
		}
	}

	/// an animation where every frame changes a single pixel, up to the byte that would end the file
	fn endless_gif(side: u16, frames: usize) -> Vec<u8> {
		let [low, high] = side.to_le_bytes();
		let heading = [b'G', b'I', b'F', b'8', b'9', b'a', low, high, low, high];
		let colors = b"\x80\0\0\0\0\0\xff\xff\xff";
		let frame = b",\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
		[&heading[..], colors, &frame.repeat(frames)].concat()
	}

	/// what is said about an untracked file, and nothing where that takes forever
	fn said_in_time(content: Vec<u8>) -> Option<Vec<String>> {
		let (sender, receiver) = std::sync::mpsc::channel();
		// a thread that never ends must not keep the test from ending
		std::thread::spawn(move || {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("images");
			fs::write(folder.join("a.gif"), content).expect("written");
			let words = ImageChange::untracked(&sandbox, &folder, "a.gif");
			sender.send(words).ok();
		});
		let wait = std::time::Duration::from_secs(60);
		receiver.recv_timeout(wait).ok()?
	}

	#[test]
	fn read_test_gif_that_ends_without_its_last_byte_comes_back() {
		let whole = [endless_gif(20, 2), Vec::from(b";")].concat();
		assert!(said_in_time(whole).is_some());
		assert!(said_in_time(endless_gif(20, 2)).is_some());
	}

	#[test]
	fn read_test_gif_with_a_damaged_block_comes_back() {
		let broken = [endless_gif(20, 2), Vec::from(b"\x99rest;")].concat();
		assert!(said_in_time(broken).is_some());
	}

	#[test]
	fn read_test_image_that_was_cut_off_says_so_whatever_its_kind_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("images");
		let mut wrong = Vec::new();
		for kind in ["png", "jpeg", "bmp", "tiff", "com.microsoft.ico"] {
			let whole = ImageHeading::made(&sandbox, kind, "128", "128");
			fs::write(folder.join("cut.png"), &whole[..whole.len() / 2]).expect("written");
			let said = ImageChange::untracked(&sandbox, &folder, "cut.png").expect("words");
			if !said[0].contains("It may be damaged") {
				wrong.push((kind, said));
			}
		}
		assert!(wrong.is_empty(), "{wrong:?}");
	}

	#[test]
	fn read_test_image_that_became_a_submodule_says_so_in_plain_words() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("outer");
		let png = ImageHeading::made(&sandbox, "png", "20", "40");
		fs::write(folder.join("a.png"), &png).expect("written");
		sandbox.git(&folder, &["add", "a.png"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=an image"]);
		fs::remove_file(folder.join("a.png")).expect("removed");
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "a.png"]);
		sandbox.git(&folder, &["mv", "inner", "a.png"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		let repository = sandbox.open(&folder);
		let changes = smol::block_on(repository.changes_of(OsStr::new("HEAD"), &[]));
		let changes = changes.expect("the changes");
		let words = changes.iter().filter_map(|diff| Some(ImageChange::of(diff, None)?.seen(&sandbox, &folder)?.words()));
		let words = words.collect::<Vec<_>>();
		assert!(!words.is_empty());
		assert!(!format!("{words:?}").contains("fatal"), "{words:?}");
	}

	#[test]
	fn read_test_untracked_image_without_the_name_of_one_is_known_by_its_content_up_to_the_limit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("images");
		let bmp = ImageHeading::made(&sandbox, "bmp", "1700", "1300");
		assert!(bmp.len() < Passage::LIMIT, "{}", bmp.len());
		assert!(bmp.len() > FileDiff::DISPLAY_LIMIT, "{}", bmp.len());
		for name in ["photo.bmp", "photo"] {
			fs::write(folder.join(name), &bmp).expect("written");
			let said = ImageChange::untracked(&sandbox, &folder, name);
			let said = said.unwrap_or_default().concat();
			assert!(said.starts_with("New: 1300 \u{d7} 1700 pixels"), "{name}: {said}");
		}
	}

	#[test]
	fn read_test_new_version_of_the_same_size_as_the_old_one_is_not_called_too_large() {
		let sandbox = Sandbox::new();
		let still = |last: &[u8]| [endless_gif(8200, 1), last.to_vec()].concat();
		let folder = sandbox.committed("images", &[("a.gif", &still(b";"))]);
		fs::write(folder.join("a.gif"), still(b"!\xfe\x01a\0;")).expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), DiffSide::Unstaged, "a.gif");
		let change = ImageChange::of(&diff, Some(Path::new("a.gif"))).expect("an image");
		let words = change.seen(&sandbox, &folder).expect("an image").words();
		for said in &words {
			assert!(said.contains("8200 \u{d7} 8200 pixels"), "{words:?}");
		}
	}

	#[test]
	fn read_test_gif_whose_frame_is_far_larger_than_its_screen_is_refused_before_it_takes_the_memory() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("images");
		// 1 GB for a file of 35 bytes, and 17 GB with the longest sides that a frame can have
		let side = 16385u16.to_le_bytes();
		let frame = [b",\0\0\0\0", &side[..], &side, b"\0\x02\x02\x44\x01\0;"].concat();
		let bomb = [endless_gif(1, 0), frame].concat();
		assert_eq!(bomb.len(), 35);
		fs::write(folder.join("a.gif"), bomb).expect("written");
		assert_eq!(
			ImageChange::untracked(&sandbox, &folder, "a.gif"),
			Some(vec![String::from("New: This image is too large to show (35 bytes)")])
		);
	}

	#[test]
	fn would_fit_test_only_an_image_that_had_no_room_waits_for_as_many_pixels_as_it_has() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("images");
		fs::write(folder.join("a.png"), ImageHeading::made(&sandbox, "png", "10", "20")).expect("written");
		let path = Path::new("a.png");
		let repository = sandbox.open(&folder);
		let diff = smol::block_on(repository.untracked_diff(path)).expect("a diff");
		let change = ImageChange::of(&diff, Some(path)).expect("an image");
		let read = |room| {
			let renderer = SvgRenderer::new(Arc::new(()));
			let image = smol::block_on(change.read(&repository.clone().into(), renderer, room));
			image.expect("an image")
		};
		let waiting = read(199);
		assert!(waiting.words()[0].starts_with("New: There's no room for this image"), "{:?}", waiting.words());
		assert_eq!([199, 200].map(|room| waiting.would_fit(room)), [false, true]);
		// neither one that shows nor one that is too large by itself is read again
		assert!(!read(200).would_fit(u64::MAX));
		let mut huge = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
		huge.extend([0, 0, 0x40, 0, 0, 0, 0x40, 0]);
		fs::write(folder.join("a.png"), huge).expect("written");
		let huge = read(ImageChange::MOST_PIXELS);
		assert!(huge.words()[0].starts_with("New: This image is too large to show"));
		assert!(!huge.would_fit(u64::MAX));
	}

	#[test]
	fn would_fit_test_what_a_file_claims_and_does_not_take_is_there_for_the_next_version() {
		let sandbox = Sandbox::new();
		// a frame of two pixels on a screen of one, with the data of both and of only one
		for (name, data, taken) in [("whole", b"\x04\x0a", 2), ("short", b"\x44\x01", 0)] {
			let gif = |last: &[u8]| {
				let screen = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff";
				let frame = b",\0\0\0\0\x02\0\x01\0\0\x02\x02";
				[&screen[..], frame, data, b"\0", last].concat()
			};
			let folder = sandbox.committed(name, &[("a.gif", &gif(b";"))]);
			fs::write(folder.join("a.gif"), gif(b"!\xfe\x01a\0;")).expect("written");
			let repository = sandbox.open(&folder);
			let diff = Sandbox::shown(&repository, DiffSide::Unstaged, "a.gif");
			let change = ImageChange::of(&diff, Some(Path::new("a.gif"))).expect("an image");
			let renderer = SvgRenderer::new(Arc::new(()));
			let image = smol::block_on(change.read(&repository.clone().into(), renderer, 3)).expect("an image");
			assert_eq!(image.pixels(), taken, "{name}: {:?}", image.words());
			// a version without room that would fit at once is read again and again for as long as it is in sight
			assert!(!image.would_fit(3 - taken), "{name}: {:?}", image.words());
		}
	}

	#[test]
	fn of_test_image_that_took_the_place_of_a_submodule_stands_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("outer");
		let png = ImageHeading::made(&sandbox, "png", "20", "40");
		sandbox.git(&folder, &["rm", "--quiet", "-r", "--cached", "inner"]);
		fs::remove_dir_all(folder.join("inner")).expect("removed");
		fs::write(folder.join("inner"), png).expect("written");
		sandbox.git(&folder, &["add", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=an image"]);
		let repository = sandbox.open(&folder);
		let changes = smol::block_on(repository.changes_of(OsStr::new("HEAD"), &[]));
		let words = changes.expect("the changes").iter().find_map(|diff| {
			let image = ImageChange::of(diff, None)?.seen(&sandbox, &folder)?;
			Some(image.words())
		});
		let new = String::from("New: 40 \u{d7} 20 pixels, 2 KB");
		assert_eq!(words, Some(vec![new]));
	}

	#[test]
	fn read_test_large_page_with_a_drawing_in_it_is_no_image() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("images");
		let mut page = Vec::from(b"<html><svg></svg>");
		page.resize(FileDiff::DISPLAY_LIMIT + 1, b'\n');
		fs::write(folder.join("page.html"), page).expect("written");
		let said = ImageChange::untracked(&sandbox, &folder, "page.html");
		assert_eq!(said, None);
	}
}
