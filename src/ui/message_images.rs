use {
	super::{image_heading::ImageHeading, message_view::MessageView, off::Off},
	crate::vcs::Repository,
	gpui::{
		App, Context, Entity, Image, ImageCacheError, ImageFormat, ImageSource, IntoElement, ParentElement, Pixels, Render,
		RenderImage, SharedString, SharedUri, SvgRenderer, Task, WeakEntity, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable,
		button::Button,
		h_flex,
		text::{
			InlineElement, InlineRenderContext, MarkdownExtensions, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
			markdown_ast::Node,
		},
		v_flex,
	},
	gpui_kit_assets::IconName,
	smol::lock::Semaphore,
	std::{
		sync::{
			Arc,
			atomic::{AtomicU64, Ordering},
		},
		thread,
	},
};

/// the images that the message of one commit shows from the web, and the button that loads them
/// the message comes from strangers, and fetching an image tells its server who reads it and when, so nothing is
/// fetched before the button is pressed
pub(super) struct MessageImages {
	repository: Repository,
	/// the addresses in the order the message has them, each with its image once that is loaded
	found: Vec<(SharedUri, Option<Arc<RenderImage>>)>,
	/// what the button was pressed to last, while images that are hidden stay loaded
	is_shown: bool,
	loading: Option<Task<()>>,
}

/// stands in a message for each image that does not show
struct MissingImages {
	images: WeakEntity<MessageImages>,
	/// the addresses of those that show, which the library draws
	showing: Vec<SharedUri>,
	/// how wide the message is, and nothing before it was drawn once
	width: Pixels,
}

/// why nothing was drawn of an image
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Undrawn {
	TooLarge,
	/// only too large for what the images before it left, so it shows once this many pixels are free
	NoRoom {
		needed: u64,
	},
	/// cut off, broken, or of a sort that is not known here
	Damaged,
}

/// one image that does not show
struct MissingImage {
	address: SharedUri,
	/// whether nothing else stands on its line
	is_alone: bool,
	/// how far the lists and quotes around it move it in at most, in sizes of the text
	indent: f32,
}

impl MissingImages {
	const WIDTH: Pixels = px(240.);
	const HEIGHT: Pixels = px(120.);
}

impl MarkdownPlugin for MissingImages {
	fn name(&self) -> &str {
		"missing-image"
	}

	fn parse(&self, node: &Node, context: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
		let source = context.source();
		// the marks of a quote and of an item in a list are no text
		let is_mark = |sign: char| sign.is_ascii_digit() || " \t>-*+.)".contains(sign);
		let (address, words) = match node {
			Node::Image(image) => (image.url.as_str(), &image.alt),
			Node::ImageReference(image) => {
				let lines = source.lines().map(|line| line.trim_start_matches(is_mark));
				// the library keeps some of the spaces in a name and drops others
				let joined = |name: &str| {
					let parts = name.split_whitespace().map(str::to_lowercase);
					parts.collect::<String>()
				};
				// the address can also stand on the line after the name
				let mut lines = lines.clone().zip(lines.skip(1).chain([""]));
				let address = lines.find_map(|(line, next)| {
					let (name, address) = line.strip_prefix('[')?.split_once("]:")?;
					let is_meant = joined(name) == joined(&image.identifier);
					let mut address = address.split_whitespace().chain(next.split_whitespace());
					address.next().filter(|_| is_meant)
				});
				(address?.trim_matches(['<', '>']), &image.alt)
			}
			_ => return None,
		};
		if self.showing.iter().any(|showing| ***showing == *address) {
			return None;
		}
		let place = node.position()?;
		let before = source.get(..place.start.offset)?.rsplit('\n').next()?;
		let after = source.get(place.end.offset..)?.lines().next();
		let marks = before.chars().take_while(|sign| is_mark(*sign));
		let missing = MissingImage {
			address: SharedUri::from(String::from(address)),
			is_alone: before.chars().all(is_mark) && after.is_none_or(|after| after.trim().is_empty()),
			// a level is less than 1.5 sizes wide in the library, and takes one of these signs or two of the others
			indent: marks.map(|sign| if "\t>".contains(sign) { 1.5 } else { 0.75 }).sum(),
		};
		Some(MarkdownNode::new(self.name(), missing).text(words.clone()))
	}

	fn render_inline(
		&self,
		node: &MarkdownNode,
		context: &InlineRenderContext,
		_: &mut Window,
		cx: &mut App,
	) -> Option<InlineElement> {
		let image = node.data::<MissingImage>()?;
		let has_failed = self.images.update(cx, |images, cx| {
			images.image(&image.address, cx);
			images.is_shown && images.loading.is_none()
		});
		let icon = Icon::new(match has_failed.unwrap_or_default() {
			true => IconName::ImageOff,
			false => IconName::Image,
		});
		let theme = cx.theme();
		let words = SharedString::from(String::from(node.as_text()));
		let width = match self.width > px(0.) {
			true => (self.width - context.font_size() * image.indent).max(px(0.)).min(Self::WIDTH),
			false => Self::WIDTH,
		};
		let place = match image.is_alone {
			true => v_flex()
				.debug_selector(|| String::from("missing image"))
				.justify_center()
				.gap_2()
				.p_2()
				.w(width)
				.h(Self::HEIGHT)
				.child(icon.large())
				.child(div().max_w_full().text_center().line_clamp(3).child(words)),
			false => h_flex()
				.debug_selector(|| String::from("missing badge"))
				.gap_1()
				.px_1()
				.max_w(width)
				.h(context.line_height())
				.child(icon.xsmall())
				.child(div().truncate().child(words)),
		};
		let place = place
			.items_center()
			.overflow_hidden()
			.text_xs()
			.text_color(theme.muted_foreground)
			.border_1()
			.border_color(theme.border)
			.rounded(theme.radius);
		Some(InlineElement::new(place))
	}
}

impl MessageImages {
	/// how many images of one message are loaded, and how many of them at once
	const MOST: usize = 20;
	const AT_ONCE: usize = 4;
	/// the longest side of an image that a graphics card takes
	const LONGEST_SIDE: u32 = 16384;
	/// how many pixels all images of one message have together, of which each takes four bytes of memory for as
	/// long as the message shows, and a few more while it is decoded
	pub(super) const MOST_PIXELS: u64 = 128 * 1024 * 1024;

	pub fn new(repository: Repository) -> Self {
		Self { repository, found: Vec::new(), is_shown: false, loading: None }
	}

	/// what counts as markdown in a message whose images are these, drawn as wide as this
	pub fn extensions(images: &Entity<Self>, width: Pixels, cx: &App) -> MarkdownExtensions {
		let shown = images.read(cx);
		let showing = shown.found.iter().filter(|(_, image)| image.is_some());
		let showing = showing.filter(|_| shown.is_shown);
		let showing = showing.map(|(address, _)| address.clone());
		let missing = MissingImages { images: images.downgrade(), showing: showing.collect(), width };
		MessageView::extensions()
			// the message is read again when there are more or fewer of them
			.parser_revision(missing.showing.len() as u64)
			.plugin(missing)
	}

	/// gives the message its images while it is drawn, which is also how their addresses are found, because then
	/// they are the ones that the markdown really has
	pub fn source(images: &Entity<Self>) -> impl Fn(&SharedUri) -> ImageSource + use<> {
		let images = images.downgrade();
		move |address| {
			let (images, address) = (images.clone(), address.clone());
			ImageSource::from(move |_: &mut Window, cx: &mut App| {
				let image = images.update(cx, |images, cx| images.image(&address, cx));
				// the message shows the description of an image that failed
				let missing = || ImageCacheError::Asset(SharedString::default());
				Some(image.ok().flatten().ok_or_else(missing))
			})
		}
	}

	fn image(&mut self, address: &SharedUri, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
		if let Some((_, image)) = self.found.iter().find(|(found, _)| found == address) {
			return image.clone().filter(|_| self.is_shown);
		}
		if self.found.len() < Self::MOST && MessageView::leads_to_the_web(address) {
			self.found.push((address.clone(), None));
			// the button of this frame is drawn already, and only a change after the frame asks for another one
			let images = cx.weak_entity();
			cx.defer(move |cx| {
				images.update(cx, |_, cx| cx.notify()).ok();
			});
		}
		None
	}

	/// shows the images or hides them, and only fetches those that are not there yet
	fn toggle(&mut self, cx: &mut Context<Self>) {
		self.is_shown = !self.is_shown;
		if self.is_shown && self.found.iter().any(|(_, image)| image.is_none()) {
			self.load(cx);
		}
		cx.notify();
	}

	/// loads the images that are not there yet
	fn load(&mut self, cx: &mut Context<Self>) {
		let slots = Arc::new(Semaphore::new(Self::AT_ONCE));
		let loaded = self.found.iter().filter_map(|(_, image)| image.as_ref());
		let loaded = loaded.map(|image| Self::pixels(image));
		let left = Self::MOST_PIXELS.saturating_sub(loaded.sum());
		let left = Arc::new(AtomicU64::new(left));
		let missing = self.found.iter().enumerate();
		let missing = missing.filter(|(_, (_, image))| image.is_none());
		let images = missing.map(|(place, (address, _))| {
			let (repository, address) = (self.repository.clone(), address.clone());
			let (renderer, slots) = (cx.svg_renderer(), Arc::clone(&slots));
			let left = Arc::clone(&left);
			let image = cx.background_spawn(self.repository.runner().until_stopped(async move {
				let _slot = slots.acquire().await;
				let bytes = repository.runner().download(repository.folder(), &address).await.ok()?;
				let format = Self::format(&bytes)?;
				Self::decode(&repository, format, bytes, renderer, &left).await
			}));
			// each shows as soon as it is there, whatever a slow server does with another one
			cx.spawn(async move |this, cx| {
				// one that i called off is missing like one that failed, and the button gets both
				let image = image.await.flatten();
				// the commit may be gone by the time an image is there
				this
					.update(cx, |this, cx| {
						if let Some((_, loaded)) = this.found.get_mut(place) {
							*loaded = image;
							cx.notify();
						}
					})
					.ok();
			})
		});
		let images = images.collect::<Vec<_>>();
		self.loading = Some(cx.spawn(async move |this, cx| {
			for image in images {
				image.await;
			}
			this
				.update(cx, |this, cx| {
					this.loading = None;
					cx.notify();
				})
				.ok();
		}));
		cx.notify();
	}

	/// whether a file is an image, where an svg is left to be the text that it is too
	pub fn is_image(bytes: &[u8]) -> bool {
		Self::format(bytes).is_some_and(|format| format != ImageFormat::Svg)
	}

	/// an image of the repository, which can be of more kinds than one from the web, with all the pixels that a
	/// message may have
	pub async fn alone(repository: &Repository, bytes: Vec<u8>, renderer: SvgRenderer) -> Option<Arc<RenderImage>> {
		let format = ImageHeading::format(&bytes)?;
		let left = AtomicU64::new(Self::MOST_PIXELS);
		Self::decode(repository, format, bytes, renderer, &left).await
	}

	/// how many pixels an image has with all of its frames
	pub(super) fn pixels(image: &RenderImage) -> u64 {
		let size = image.size(0).map(|side| u64::from(u32::from(side)));
		size.width * size.height * image.frame_count() as u64
	}

	pub(super) async fn decode(
		repository: &Repository,
		format: ImageFormat,
		bytes: Vec<u8>,
		renderer: SvgRenderer,
		left: &AtomicU64,
	) -> Option<Arc<RenderImage>> {
		let image = Image::from_bytes(format, bytes);
		let drawn = Self::draw(repository, image, renderer, left).await;
		drawn.ok().map(|(_, drawn)| drawn)
	}

	/// the image as it is drawn, and the file that it was drawn from
	/// an svg becomes a png first, so the app itself never reads one
	/// an image takes its pixels from those that are left before anything takes the memory for them
	pub(super) async fn draw(
		repository: &Repository,
		image: Image,
		renderer: SvgRenderer,
		left: &AtomicU64,
	) -> Result<(Arc<Image>, Arc<RenderImage>), Undrawn> {
		let image = match image.format() {
			ImageFormat::Svg => {
				let png = repository.runner().draw(repository.folder(), image.bytes()).await;
				Image::from_bytes(ImageFormat::Png, png.ok_or(Undrawn::Damaged)?)
			}
			_ => image,
		};
		if Self::says_too_large(image.format(), image.bytes()) {
			return Err(Undrawn::TooLarge);
		}
		if !Self::is_whole(image.format(), image.bytes()) {
			return Err(Undrawn::Damaged);
		}
		let size = Self::size(image.format(), image.bytes());
		let (width, height, frames) = size.ok_or(Undrawn::Damaged)?;
		let pixels = u64::from(width) * u64::from(height) * frames as u64;
		if pixels > Self::MOST_PIXELS {
			return Err(Undrawn::TooLarge);
		}
		left
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(pixels))
			.map_err(|_| Undrawn::NoRoom { needed: pixels })?;
		let image = Arc::new(image);
		let source = Arc::clone(&image);
		// on a thread of its own, because a file that a decoder panics over would end the app
		let decoding = thread::Builder::new().spawn(move || source.to_image_data(renderer).ok());
		let drawn = decoding.ok().and_then(|decoding| decoding.join().ok()?);
		// a file can claim more than it takes, and the rest is there for the next one
		let taken = drawn.as_deref().map_or(0, Self::pixels);
		left.fetch_add(pixels.saturating_sub(taken), Ordering::Relaxed);
		Ok((image, drawn.ok_or(Undrawn::Damaged)?))
	}

	/// whether a side is longer than any image may have it, by what the file says about itself
	fn says_too_large(format: ImageFormat, bytes: &[u8]) -> bool {
		let size = Self::size(format, bytes);
		size.is_some_and(|(width, height, _)| width.max(height) > Self::LONGEST_SIDE)
	}

	/// whether a file goes on to its end, for the kinds whose decoder says nothing about a part that is missing
	fn is_whole(format: ImageFormat, bytes: &[u8]) -> bool {
		match format {
			ImageFormat::Gif => Self::gif_size(bytes).is_some(),
			// other data can follow the end, and a small picture before the frame has an end of its own
			ImageFormat::Jpeg => {
				Self::jpeg_frame(bytes).is_some_and(|frame| frame.windows(2).any(|pair| pair == [0xff, 0xd9]))
			}
			_ => true,
		}
	}

	/// the width, the height and the number of frames that a file says it has, read without decoding any of it
	/// there can be fewer frames but never more, and a file that hides its size from this has none
	fn size(format: ImageFormat, bytes: &[u8]) -> Option<(u32, u32, usize)> {
		let number = |place, length| ImageHeading::little(bytes, place, length);
		let (width, height, frames) = match format {
			ImageFormat::Png => (number(16, 4)?.swap_bytes(), number(20, 4)?.swap_bytes(), 1),
			ImageFormat::Jpeg => {
				let [high, low, width_high, width_low] = *Self::jpeg_frame(bytes)?.first_chunk()?;
				let side = |high, low| u32::from(u16::from_be_bytes([high, low]));
				(side(width_high, width_low), side(high, low), 1)
			}
			ImageFormat::Gif => {
				// a frame can be larger than the screen, and takes the memory before it is cut to that
				let (width, height, frames) = Self::gif_size(bytes).unwrap_or_default();
				(number(6, 2)?.max(width), number(8, 2)?.max(height), frames.max(1))
			}
			ImageFormat::Webp => match bytes.get(12..16)? {
				b"VP8X" => {
					let frames = bytes.windows(4).filter(|name| *name == b"ANMF").count();
					(number(24, 3)? + 1, number(27, 3)? + 1, frames.max(1))
				}
				b"VP8L" => {
					let sides = number(21, 4)?;
					((sides & 0x3fff) + 1, (sides >> 14 & 0x3fff) + 1, 1)
				}
				_ => (number(26, 2)? & 0x3fff, number(28, 2)? & 0x3fff, 1),
			},
			format => {
				let (width, height) = ImageHeading::size(format, bytes)?;
				(width, height, 1)
			}
		};
		(width > 0 && height > 0).then_some((width, height, frames))
	}

	/// the longest sides of all frames and how many there are, and nothing for a file with any part that the decoder
	/// refuses, because it loses its place in the file over that and can try to read the same part forever
	fn gif_size(bytes: &[u8]) -> Option<(u32, u32, usize)> {
		// the last bits say how long the list of colors is
		let colors = |flags: u8| match flags & 0x80 {
			0 => 0,
			_ => 6 << (flags & 7),
		};
		let side = |low: u8, high: u8| u32::from(u16::from_le_bytes([low, high]));
		let (mut width, mut height, mut frames) = (0, 0, 0);
		let mut rest = bytes.get(13 + colors(*bytes.get(10)?)..)?;
		loop {
			rest = match rest {
				[b';', ..] => return Some((width, height, frames)),
				[b'!', 0xf9, 4, _, _, _, _, 0, rest @ ..] => rest,
				[b'!', 0x01 | 0xfe | 0xff, rest @ ..] => Self::gif_data(rest)?.1,
				[b',', _, _, _, _, low, high, low_height, high_height, flags, rest @ ..] => {
					width = width.max(side(*low, *high));
					height = height.max(side(*low_height, *high_height));
					frames += 1;
					match rest.get(colors(*flags)..)? {
						[bits @ 1..=11, rest @ ..] => {
							let (data, rest) = Self::gif_data(rest)?;
							Self::has_known_codes(*bits, &data).then_some(rest)?
						}
						_ => return None,
					}
				}
				_ => return None,
			};
		}
	}

	/// data that comes in parts, which each say how long they are up to one without any length, and what follows it
	fn gif_data(mut rest: &[u8]) -> Option<(Vec<u8>, &[u8])> {
		let mut data = Vec::new();
		loop {
			let (length, after) = rest.split_first()?;
			if *length == 0 {
				return Some((data, after));
			}
			let (part, others) = after.split_at_checked(usize::from(*length))?;
			data.extend(part);
			rest = others;
		}
	}

	/// whether every code in the data of a frame has a meaning by the time it comes, where a color takes this many bits
	/// each code but the first gives a meaning to one more, and codes grow longer as there are more of them
	fn has_known_codes(bits: u8, data: &[u8]) -> bool {
		const LONGEST: u32 = 12;
		// this code forgets all others, and the one behind it ends the data
		let clear = 1 << bits;
		let start = (u32::from(bits) + 1, clear + 2, true);
		let (mut length, mut next, mut is_first) = start;
		let (mut held, mut count) = (0, 0);
		for byte in data {
			held |= u32::from(*byte) << count;
			count += 8;
			while count >= length {
				let code = held & ((1 << length) - 1);
				held >>= length;
				count -= length;
				if code == clear {
					(length, next, is_first) = start;
				} else if code == clear + 1 {
					return true;
				} else if code > next || is_first && code == next {
					return false;
				} else if is_first {
					is_first = false;
				} else if next < 1 << LONGEST {
					if next + 1 >= 1 << length && length < LONGEST {
						length += 1;
					}
					next += 1;
				}
			}
		}
		true
	}

	/// the file from the size of its frame on, which stands behind parts that each say how long they are
	fn jpeg_frame(bytes: &[u8]) -> Option<&[u8]> {
		let mut rest = bytes.get(2..)?;
		loop {
			rest = match rest {
				[0xff, 0xff, ..] => &rest[1..],
				[0xff, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf, _, _, _, frame @ ..] => return Some(frame),
				[0xff, 0xc4 | 0xc8 | 0xcc | 0xda..=0xfe, high, low, ..] => {
					rest.get(2 + usize::from(u16::from_be_bytes([*high, *low]))..)?
				}
				_ => return None,
			};
		}
	}

	/// the kind of an image by its first bytes, because a name or a server can say anything
	pub(super) fn format(bytes: &[u8]) -> Option<ImageFormat> {
		match bytes {
			[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some(ImageFormat::Png),
			[0xff, 0xd8, 0xff, ..] => Some(ImageFormat::Jpeg),
			[b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some(ImageFormat::Gif),
			[b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some(ImageFormat::Webp),
			// an svg is xml, and can have a byte order mark, comments and more before its first tag, so every text
			// that begins as xml is given to the parser, which refuses all others
			text => {
				let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
				let is_xml = text.trim_ascii_start().starts_with(b"<");
				is_xml.then_some(ImageFormat::Svg)
			}
		}
	}
}

impl Render for MessageImages {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let is_loading = self.loading.is_some();
		div().when(!self.found.is_empty(), |place| {
			let label = match (is_loading, self.is_shown) {
				(true, _) => "Loading Images\u{2026}",
				(false, true) => "Hide Images",
				(false, false) => "Load Images",
			};
			place.child(
				Button::new("load-images")
					.label(label)
					.xsmall()
					.off(is_loading)
					.on_click(cx.listener(|this, _, _, cx| this.toggle(cx))),
			)
		})
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{MessageImages, MessageView},
		crate::sandbox::{Random, Sandbox},
		gpui::{
			AppContext, Context, Entity, ImageFormat, InteractiveElement, IntoElement, Modifiers, ParentElement, Pixels,
			Render, RenderImage, SharedString, Styled, SvgRenderer, TestAppContext, VisualTestContext, Window, div, point,
			px, size,
		},
		std::{
			fs,
			io::ErrorKind,
			net::TcpListener,
			path::Path,
			process::Command,
			sync::{Arc, atomic::AtomicU64},
			thread,
			time::{Duration, Instant},
		},
	};

	/// a message as the details of a commit draw it, with its button in the corner of the window
	struct Pane {
		images: Entity<MessageImages>,
		message: SharedString,
		width: Pixels,
	}

	impl Render for Pane {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let message = MessageView::of("commit", self.message.clone(), &self.images);
			let button = div().h(px(30.)).child(self.images.clone());
			let message = div().debug_selector(|| String::from("message")).w(self.width).child(message);
			div().child(button).child(message)
		}
	}

	impl Pane {
		const WIDTH: Pixels = px(300.);
		/// one pixel, the smallest file of its kind that decodes
		const WEBP: &'static [u8] =
			b"RIFF\"\0\0\0WEBPVP8 \x16\0\0\0\x30\x01\0\x9d\x01\x2a\x01\0\x01\0\x0e\xc0\xfe\x25\xa4\0\x03p\0\0\0\0";
		const SVG: &'static str =
			"<svg xmlns='http://www.w3.org/2000/svg' width='600' height='200'><rect width='600' height='200'/></svg>";

		fn svg(size: &str, content: &str) -> Vec<u8> {
			format!("<svg xmlns='http://www.w3.org/2000/svg' {size}>{content}</svg>").into_bytes()
		}

		/// a sandbox whose web is the folder web in it, where every address is a file by its last part
		fn web() -> Sandbox {
			let sandbox = Sandbox::new();
			fs::create_dir(sandbox.root().join("web")).expect("a new folder");
			sandbox.set_curl(
				r#"while [ $# -gt 0 ]; do
	case "$1" in --output) output="$2";; --url) address="$2";; esac
	shift
done
cd "$(dirname "$0")"
mkdir -p running
mkdir "running/$$"
ls running | wc -l >> most
sleep 0.05
cp "web/${address##*/}" "$output"
result=$?
rmdir "running/$$"
exit $result"#,
			);
			sandbox
		}

		fn shown(sandbox: &Sandbox, message: &str, app: &mut TestAppContext) -> (Entity<MessageImages>, VisualTestContext) {
			Self::shown_in(Self::WIDTH, sandbox, message, app)
		}

		fn shown_in(
			width: Pixels,
			sandbox: &Sandbox,
			message: &str,
			app: &mut TestAppContext,
		) -> (Entity<MessageImages>, VisualTestContext) {
			app.update(gpui_component::init);
			let repository = sandbox.open(sandbox.root()).into();
			let message = SharedString::from(MessageView::with_its_lines(message));
			let (pane, cx) =
				app.add_window_view(|_, cx| Self { images: cx.new(|_| MessageImages::new(repository)), message, width });
			let images = pane.read_with(cx, |pane, _| pane.images.clone());
			cx.run_until_parked();
			(images, cx.clone())
		}

		/// a click where the button is, if there is one
		fn press(cx: &mut VisualTestContext) {
			cx.simulate_click(point(px(15.), px(10.)), Modifiers::none());
			cx.run_until_parked();
		}

		/// the images are fetched outside of the clock of the test
		fn finished(images: &Entity<MessageImages>, cx: &mut VisualTestContext) {
			let began = Instant::now();
			while images.read_with(cx, |images, _| images.loading.is_some()) {
				assert!(began.elapsed() < Duration::from_secs(20), "it never ended");
				thread::sleep(Duration::from_millis(5));
				cx.run_until_parked();
			}
		}

		fn found(images: &Entity<MessageImages>, cx: &mut VisualTestContext) -> Vec<(String, bool)> {
			images.read_with(cx, |images, _| {
				let found = images.found.iter();
				found.map(|(address, image)| (address.to_string(), image.is_some())).collect()
			})
		}

		/// the last word of every command that ran, which is the address where it was curl
		fn fetched(sandbox: &Sandbox) -> Vec<String> {
			let commands = sandbox.entries().into_iter().map(|entry| entry.command);
			// an svg that was fetched is drawn by another command
			let commands = commands.filter(|command| !command.starts_with("sips "));
			let addresses = commands.filter_map(|command| Some(String::from(command.rsplit(' ').next()?)));
			let mut addresses = addresses.collect::<Vec<_>>();
			addresses.sort();
			addresses
		}

		fn height(cx: &mut VisualTestContext) -> f32 {
			let bounds = cx.debug_bounds("message").expect("a message");
			f32::from(bounds.size.height)
		}
	}

	impl MessageImages {
		pub fn press(&mut self, cx: &mut Context<Self>) {
			self.toggle(cx);
		}

		pub fn state(&self) -> (usize, usize, bool) {
			let loaded = self.found.iter().filter(|(_, image)| image.is_some());
			(self.found.len(), loaded.count(), self.loading.is_some())
		}

		fn drawn(sandbox: &Sandbox, bytes: Vec<u8>) -> Option<Arc<RenderImage>> {
			let repository = sandbox.open(sandbox.root()).into();
			let format = Self::format(&bytes)?;
			let renderer = SvgRenderer::new(Arc::new(()));
			let left = AtomicU64::new(Self::MOST_PIXELS);
			smol::block_on(Self::decode(&repository, format, bytes, renderer, &left))
		}

		/// width and height of what the bytes decode to
		fn decoded(sandbox: &Sandbox, bytes: Vec<u8>) -> Option<(i32, i32)> {
			let size = Self::drawn(sandbox, bytes)?.size(0);
			Some((size.width.0, size.height.0))
		}
	}

	#[test]
	fn format_test_first_bytes_decide_and_nothing_else_is_an_image() {
		let cases: [(&[u8], Option<ImageFormat>); 14] = [
			(b"\x89PNG\r\n\x1a\n....", Some(ImageFormat::Png)),
			(b"\xff\xd8\xff\xe0....", Some(ImageFormat::Jpeg)),
			(b"GIF87a..", Some(ImageFormat::Gif)),
			(b"GIF89a..", Some(ImageFormat::Gif)),
			(b"RIFF\x01\x02\x03\x04WEBPVP8 ", Some(ImageFormat::Webp)),
			(b"<svg/>", Some(ImageFormat::Svg)),
			(b"\xef\xbb\xbf\r\n <?xml version='1.0'?>", Some(ImageFormat::Svg)),
			// a sound is a riff file as well
			(b"RIFF\x01\x02\x03\x04WAVEfmt ", None),
			(b"\x89PNG", None),
			(b"BM....", None),
			(b"{\"error\": \"<svg/>\"}", None),
			(b"%PDF-1.7", None),
			(b"", None),
			(b"\xef\xbb\xbf", None),
		];
		for (bytes, format) in cases {
			assert_eq!(MessageImages::format(bytes), format, "{bytes:?}");
		}
	}

	#[test]
	fn decode_test_every_kind_is_drawn_in_its_size_and_a_broken_one_is_nothing() {
		let sandbox = Sandbox::new();
		let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.png");
		let small = |format: &str| {
			let file = sandbox.root().join(format);
			let made = Command::new("sips")
				.args(["-s", "format", format, "--resampleHeightWidth", "20", "40"])
				.args([&icon, Path::new("--out"), &file])
				.output();
			assert!(made.expect("sips runs").status.success());
			fs::read(file).expect("an image")
		};
		for format in ["png", "jpeg", "gif"] {
			let bytes = small(format);
			let half = bytes[..bytes.len() / 8].to_vec();
			let decoded = |bytes| MessageImages::decoded(&sandbox, bytes);
			assert_eq!(decoded(bytes), Some((40, 20)), "{format}");
			assert_eq!(decoded(half), None, "{format}");
		}
		let badge = Pane::svg("viewBox='0 0 88 20'", "<rect width='88' height='20'/>");
		for (bytes, size) in [
			(Pane::WEBP.to_vec(), Some((1, 1))),
			(Pane::WEBP[..20].to_vec(), None),
			(Vec::from(Pane::SVG), Some((600, 200))),
			(badge, Some((88, 20))),
		] {
			let said = String::from_utf8_lossy(&bytes).into_owned();
			assert_eq!(MessageImages::decoded(&sandbox, bytes), size, "{said}");
		}
		for page in [
			"<!DOCTYPE html><html><body><svg/></body></html>",
			"<html xmlns='http://www.w3.org/1999/xhtml'><body/></html>",
			"<svg",
			"<",
		] {
			let decoded = MessageImages::decoded(&sandbox, Vec::from(page));
			assert_eq!(decoded, None, "{page}");
		}
	}

	#[test]
	fn says_too_large_test_longest_side_is_the_limit_and_half_a_heading_is_left_to_the_decoder() {
		let png = |width: u32, height: u32| {
			let heading = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
			[&heading[..], &width.to_be_bytes(), &height.to_be_bytes(), b"\x08\x06"].concat()
		};
		let gif =
			|width: u16, height: u16| [&b"GIF89a"[..], &width.to_le_bytes(), &height.to_le_bytes(), b"\xf7\xff"].concat();
		for (bytes, format, expected) in [
			(png(16384, 16384), ImageFormat::Png, false),
			(png(16385, 1), ImageFormat::Png, true),
			(png(1, u32::MAX), ImageFormat::Png, true),
			(png(16385, 1)[..19].to_vec(), ImageFormat::Png, false),
			(gif(16384, 16384), ImageFormat::Gif, false),
			(gif(16385, 1), ImageFormat::Gif, true),
			(gif(1, u16::MAX), ImageFormat::Gif, true),
			(gif(16385, 1)[..7].to_vec(), ImageFormat::Gif, false),
		] {
			assert_eq!(MessageImages::says_too_large(format, &bytes), expected, "{bytes:?}");
		}
	}

	#[test]
	fn size_test_every_kind_says_its_sides_and_never_fewer_frames_than_it_has() {
		let webp = |kind: &[u8], rest: &[u8]| [b"RIFF\0\0\0\0WEBP", kind, b"\0\0\0\0", rest].concat();
		let animated = b"\x02\0\0\0\xff\x0f\0\x01\0\x01ANIM....ANMF....ANMF....";
		let jpeg = |heading: &[u8]| {
			// a small picture inside of the first part is not the picture
			let first = b"\xff\xd8\xff\xe1\0\x0b\xff\xc0\0\x0b\x08\0\x01\0\x01";
			[first, heading].concat()
		};
		let frame = b"\xff\xff\xc2\0\x0b\x08\x01\x02\x03\x04\x01";
		for (format, bytes, expected) in [
			(ImageFormat::Webp, Pane::WEBP.to_vec(), Some((1, 1, 1))),
			(ImageFormat::Webp, webp(b"VP8X", animated), Some((4096, 0x1_0002, 2))),
			(ImageFormat::Webp, webp(b"VP8L", b"\x2f\xff\xff\xff\x0f"), Some((16384, 16384, 1))),
			(ImageFormat::Webp, webp(b"VP8X", b"\x02\0"), None),
			(ImageFormat::Gif, Pane::gif(300, 3), Some((300, 300, 3))),
			(ImageFormat::Jpeg, jpeg(frame), Some((0x304, 0x102, 1))),
			// one that leaves its height to a later part
			(ImageFormat::Jpeg, jpeg(b"\xff\xc0\0\x0b\x08\0\0\0\x01"), None),
			(ImageFormat::Jpeg, jpeg(b"\xff\xd9"), None),
			(ImageFormat::Jpeg, jpeg(b"\0\xff\xc0\0\x0b\x08\0\x01\0\x01"), None),
			(ImageFormat::Jpeg, jpeg(b"\xff\xe1\xff\xff"), None),
			(ImageFormat::Jpeg, jpeg(b"\xff\xc0\0"), None),
		] {
			assert_eq!(MessageImages::size(format, &bytes), expected, "{bytes:?}");
		}
	}

	#[test]
	fn load_test_images_of_one_message_never_take_more_memory_together_than_the_limit() {
		let sandbox = Pane::web();
		let web = sandbox.root().join("web");
		// each of them is a little more than a third of what one message may have
		let bytes = Pane::gif(4096, 1);
		let part = Pane::gif(4096, 3);
		const { assert!(MessageImages::MOST_PIXELS / 3 < 4096 * 4096 * 3) };
		for name in ["a", "b", "c"] {
			fs::write(web.join(name), &part).expect("written");
		}
		let mut app = TestAppContext::single();
		let message = "![a](https://a.example/a)\n![b](https://a.example/b)\n![c](https://a.example/c)";
		let (images, mut cx) = Pane::shown(&sandbox, message, &mut app);
		let mut load = || {
			Pane::press(&mut cx);
			Pane::finished(&images, &mut cx);
			images.read_with(&cx, |images, _| images.state())
		};
		assert_eq!(load(), (3, 2, false));
		// what is loaded still counts when it was hidden, and then a smaller one has its place
		assert_eq!(load(), (3, 2, false));
		assert_eq!(load(), (3, 2, false));
		for name in ["a", "b", "c"] {
			fs::write(web.join(name), &bytes).expect("written");
		}
		assert_eq!(load(), (3, 2, false));
		assert_eq!(load(), (3, 3, false));
	}

	#[test]
	fn decode_test_svg_draws_the_images_it_holds_and_never_a_file_or_an_address_it_names() {
		let sandbox = Sandbox::new();
		let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.png");
		let copy = sandbox.root().join("copy.svg");
		fs::write(&copy, Pane::SVG).expect("written");
		let server = TcpListener::bind("127.0.0.1:0").expect("a free port");
		server.set_nonblocking(true).expect("it does not wait");
		let web = format!("http://{}/a.png", server.local_addr().expect("an address"));
		let inner = "data:image/svg+xml;base64,PHN2ZyB4bWxucz0naHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmcnIHdpZHRoPSc5JyBoZWlnaHQ9JzknPjxyZWN0IHdpZHRoPSc5JyBoZWlnaHQ9JzknLz48L3N2Zz4=";
		let naming = |address: &str| {
			let image = format!("<image href='{address}' width='9' height='9'/>");
			let svg = Pane::svg("width='10' height='10'", &image);
			let image = MessageImages::drawn(&sandbox, svg).expect("an image");
			image.as_bytes(0).expect("one frame").to_vec()
		};
		let missing = naming("/nowhere/a.png");
		assert!(naming(inner) != missing, "the image it holds");
		// the folder of a test is the one of the project, so the short name leads to the icon too
		for address in [
			icon.display().to_string(),
			format!("file://{}", icon.display()),
			String::from("assets/icon.png"),
			copy.display().to_string(),
			String::from("copy.svg"),
			web,
		] {
			assert!(naming(&address) == missing, "{address}");
		}
		let asked = server.accept().map(|_| ()).map_err(|error| error.kind());
		assert_eq!(asked, Err(ErrorKind::WouldBlock));
	}

	#[test]
	fn decode_test_svg_that_names_a_pipe_comes_back() {
		let sandbox = Sandbox::new();
		let pipe = sandbox.root().join("pipe");
		let made = Command::new("mkfifo").arg(&pipe).status();
		assert!(made.expect("mkfifo runs").success());
		let image = format!("<image href='{}'/><rect width='9' height='9'/>", pipe.display());
		let svg = Pane::svg("width='10' height='10'", &image);
		assert_eq!(MessageImages::decoded(&sandbox, svg), Some((10, 10)));
	}

	#[test]
	fn decode_test_svg_made_to_exhaust_the_app_is_refused_or_drawn_but_ends_nothing() {
		let sandbox = Sandbox::new();
		let size = "width='10' height='10'";
		let nested = |depth: usize| {
			let (open, close) = ("<g opacity='.5'>".repeat(depth), "</g>".repeat(depth));
			Pane::svg(size, &format!("{open}<path d='M0 0h9v9z'/>{close}"))
		};
		// masks that each lead to the next one are as deep without any nesting
		let chained = |length: usize| {
			let masks = (0..length).map(|number| {
				let next = number + 1;
				format!("<mask id='a{number}' mask='url(#a{next})'><rect width='9' height='9'/></mask>")
			});
			let masks = masks.collect::<String>();
			let drawn = "<rect width='9' height='9' mask='url(#a0)'/>";
			Pane::svg(size, &format!("{masks}{drawn}"))
		};
		let file = sandbox.root().join("chained.svg");
		fs::write(&file, chained(100_000)).expect("written");
		let packed = Command::new("sh").args(["-c", "gzip -c \"$1\" | base64", "sh"]).arg(&file).output().expect("sh runs");
		let packed = String::from_utf8(packed.stdout).expect("base64 is text");
		let packed = format!("<image width='9' height='9' href='data:image/svg+xml;base64,{}'/>", packed.trim_end());
		for svg in [nested(900), nested(100_000), chained(50_000), Pane::svg(size, &packed)] {
			assert!(svg.len() < 10_000_000, "it would never be fetched");
			MessageImages::decoded(&sandbox, svg);
		}
		let laughs = (1..10).map(|level| {
			let inner = format!("&l{};", level - 1).repeat(10);
			format!("<!ENTITY l{level} '{inner}'>")
		});
		let laughs = laughs.collect::<String>();
		let text = Pane::svg(size, "<text>&l9;</text>");
		let mut bomb = format!("<!DOCTYPE svg [<!ENTITY l0 'ha'>{laughs}]>").into_bytes();
		bomb.extend(text);
		assert_eq!(MessageImages::decoded(&sandbox, bomb), None);
	}

	#[test]
	fn load_test_nothing_is_fetched_before_the_press_and_then_each_image_of_the_web_once() {
		let sandbox = Pane::web();
		let web = sandbox.root().join("web");
		fs::write(web.join("one"), Pane::SVG).expect("written");
		fs::write(web.join("two"), Pane::WEBP).expect("written");
		let mut app = TestAppContext::single();
		let (images, mut cx) = Pane::shown(
			&sandbox,
			"subject\n\n![a](https://a.example/one) and ![b][ref]\n![again](https://a.example/one)\n\
			 ![file](file:///etc/hosts) ![path](/etc/hosts) ![data](data:image/gif;base64,R0lGODlh)\n\
			 `![code](https://a.example/code)` [link](https://a.example/link) <img src=\"https://a.example/html\">\n\n\
			 ```\n![block](https://a.example/block)\n```\n\n[ref]: HTTP://b.example/two",
			&mut app,
		);
		let addresses = ["https://a.example/one", "HTTP://b.example/two"];
		let found = |loaded| addresses.map(|address| (String::from(address), loaded));
		assert_eq!(Pane::found(&images, &mut cx), found(false));
		assert_eq!(Pane::fetched(&sandbox), [""; 0]);
		Pane::press(&mut cx);
		// off while they load, so a second press asks for nothing
		assert!(images.read_with(&cx, |images, _| images.loading.is_some()));
		Pane::press(&mut cx);
		Pane::finished(&images, &mut cx);
		assert_eq!(Pane::found(&images, &mut cx), found(true));
		// when all are there it hides them and shows them, and fetches nothing
		for _ in 0..3 {
			Pane::press(&mut cx);
			Pane::finished(&images, &mut cx);
		}
		assert_eq!(Pane::fetched(&sandbox), ["HTTP://b.example/two", "https://a.example/one"]);
		let left = fs::read_dir(sandbox.root().join("downloads")).expect("a folder");
		assert_eq!(left.count(), 0);
	}

	#[test]
	fn load_test_message_without_an_image_of_the_web_has_no_button() {
		let sandbox = Pane::web();
		let mut app = TestAppContext::single();
		let message = "subject\n\nsee https://a.example/one.png\n![a](one.png) \\![b](https://a.example/b)";
		let (images, mut cx) = Pane::shown(&sandbox, message, &mut app);
		Pane::press(&mut cx);
		assert_eq!(Pane::found(&images, &mut cx), []);
		assert!(images.read_with(&cx, |images, _| images.loading.is_none()));
		assert_eq!(Pane::fetched(&sandbox), [""; 0]);
	}

	#[test]
	fn load_test_long_message_gets_its_first_twenty_images_a_few_at_a_time() {
		let sandbox = Pane::web();
		let address = |number: usize| format!("https://a.example/{number:02}");
		for number in 0..25 {
			let file = sandbox.root().join(format!("web/{number:02}"));
			fs::write(file, Pane::WEBP).expect("written");
		}
		let images = (0..25).map(|number| format!("![{number}]({})\n", address(number)));
		// longer than what is parsed in the moment it is drawn
		let message = format!("{}{}", "word ".repeat(2000), images.collect::<String>());
		let mut app = TestAppContext::single();
		let (images, mut cx) = Pane::shown(&sandbox, &message, &mut app);
		Pane::press(&mut cx);
		Pane::finished(&images, &mut cx);
		let first = (0..20).map(address).collect::<Vec<_>>();
		assert_eq!(Pane::fetched(&sandbox), first);
		let loaded = first.into_iter().map(|address| (address, true));
		assert_eq!(Pane::found(&images, &mut cx), loaded.collect::<Vec<_>>());
		let running = fs::read_to_string(sandbox.root().join("most")).expect("counted");
		let running = running.lines().map(|line| line.trim().parse::<usize>());
		let most = running.map(|count| count.expect("a number")).max();
		let most = most.expect("a count");
		assert!(most <= 4, "{most} ran at once");
	}

	#[test]
	fn load_test_slow_image_holds_back_none_of_those_behind_it() {
		let sandbox = Sandbox::new();
		sandbox.set_curl(&format!(
			"while [ $# -gt 1 ]; do
	[ \"$1\" = --output ] && output=\"$2\"
	shift
done
cd \"$(dirname \"$0\")\"
case \"$1\" in */slow) {};; esac
cp image \"$output\"",
			Sandbox::waits_while("[ ! -e go ]")
		));
		fs::write(sandbox.root().join("image"), Pane::WEBP).expect("written");
		let mut app = TestAppContext::single();
		let message = "![a](https://a.example/slow)\n![b](https://a.example/b)\n![c](https://a.example/c)";
		let (images, mut cx) = Pane::shown(&sandbox, message, &mut app);
		Pane::press(&mut cx);
		let began = Instant::now();
		while images.read_with(&cx, |images, _| images.state()) != (3, 2, true) {
			assert!(began.elapsed() < Duration::from_secs(20), "they waited");
			thread::sleep(Duration::from_millis(5));
			cx.run_until_parked();
		}
		fs::write(sandbox.root().join("go"), "").expect("written");
		Pane::finished(&images, &mut cx);
		assert_eq!(images.read_with(&cx, |images, _| images.state()), (3, 3, false));
	}

	#[test]
	fn load_test_image_that_failed_keeps_its_description_and_can_be_tried_again() {
		let sandbox = Pane::web();
		let web = sandbox.root().join("web");
		fs::write(web.join("good"), Pane::SVG).expect("written");
		fs::write(web.join("page.png"), "<!DOCTYPE html><p>sign in").expect("written");
		let mut app = TestAppContext::single();
		let message = "![a](https://a.example/page.png)\n![b](https://a.example/gone)\n![c](https://a.example/good)";
		let (images, mut cx) = Pane::shown(&sandbox, message, &mut app);
		let boxes = Pane::height(&mut cx);
		assert!((360. ..450.).contains(&boxes), "{boxes}");
		Pane::press(&mut cx);
		Pane::finished(&images, &mut cx);
		let loaded = Pane::found(&images, &mut cx).into_iter();
		assert_eq!(loaded.map(|(_, loaded)| loaded).collect::<Vec<_>>(), [false, false, true]);
		// two of the three still have the box of 120 points, and the image is as wide as the pane, a third as
		// tall as wide
		let shrunk = boxes - Pane::height(&mut cx);
		assert!((10. ..=20.).contains(&shrunk), "{shrunk}");
		fs::write(web.join("gone"), Pane::WEBP).expect("written");
		// hidden, all three are boxes again and nothing is fetched
		Pane::press(&mut cx);
		assert!(images.read_with(&cx, |images, _| images.loading.is_none()));
		assert_eq!(Pane::height(&mut cx), boxes);
		Pane::press(&mut cx);
		Pane::finished(&images, &mut cx);
		assert_eq!(
			Pane::fetched(&sandbox),
			[
				"https://a.example/gone",
				"https://a.example/gone",
				"https://a.example/good",
				"https://a.example/page.png",
				"https://a.example/page.png",
			]
		);
		assert_eq!(images.read_with(&cx, |images, _| images.state()), (3, 2, false));
	}

	#[test]
	fn source_test_image_wider_than_the_pane_is_as_wide_as_the_pane_in_its_shape() {
		let sandbox = Pane::web();
		// three times as wide as tall, and as wide as two panes
		fs::write(sandbox.root().join("web/wide"), Pane::SVG).expect("written");
		let mut app = TestAppContext::single();
		let (images, mut cx) = Pane::shown(&sandbox, "![wide](https://a.example/wide)", &mut app);
		let place = Pane::height(&mut cx);
		assert!((120. ..140.).contains(&place), "{place}");
		Pane::press(&mut cx);
		Pane::finished(&images, &mut cx);
		let height = Pane::height(&mut cx);
		assert!((100. ..110.).contains(&height), "{height}");
	}

	#[test]
	fn render_inline_test_box_has_its_size_and_fits_a_narrow_pane_and_a_badge_stays_on_its_line() {
		let sandbox = Pane::web();
		let long = "a long description ".repeat(40);
		for (message, selector, width, height) in [
			("![a](https://a.example/a)", "missing image", 240., 120.),
			("![](https://a.example/a)", "missing image", 240., 120.),
			("- ![a](https://a.example/a)", "missing image", 240., 120.),
			("![a][r]\n\n[r]: <https://a.example/a>", "missing image", 240., 120.),
			(&format!("![{long}](https://a.example/a)"), "missing image", 240., 120.),
			// every way in which a message can say what a name stands for
			("![a][r]\n\n> [r]: https://a.example/a", "missing image", 240., 120.),
			("![a][r]\n\n[r]:\nhttps://a.example/a", "missing image", 240., 120.),
			("![a][r]\n\n> [r]:\n> <https://a.example/a>", "missing image", 240., 120.),
			("![a][r  X]\n\n[R x]: https://a.example/a", "missing image", 240., 120.),
			// addresses that are never loaded, too
			("![a](file:///etc/hosts)", "missing image", 240., 120.),
		] {
			let mut app = TestAppContext::single();
			let (_, mut cx) = Pane::shown(&sandbox, message, &mut app);
			let place = cx.debug_bounds(selector).expect(message).size;
			assert_eq!(place, size(px(width), px(height)), "{message}");
		}
		let badge = format!("Build ![{long}](https://a.example/a) passed");
		let mut app = TestAppContext::single();
		let (_, mut cx) = Pane::shown(&sandbox, &badge, &mut app);
		assert!(cx.debug_bounds("missing image").is_none());
		let place = cx.debug_bounds("missing badge").expect("a badge").size;
		assert!(place.width <= Pane::WIDTH && place.height < px(30.), "{place:?}");
		let mut app = TestAppContext::single();
		let (_, mut cx) = Pane::shown_in(px(150.), &sandbox, "![a](https://a.example/a)", &mut app);
		let place = cx.debug_bounds("missing image").expect("a box").size;
		assert_eq!(place, size(px(150.), px(120.)));
	}

	#[test]
	fn render_inline_test_box_in_lists_and_quotes_ends_with_a_narrow_pane() {
		let sandbox = Pane::web();
		for (width, before) in [
			(150., "- "),
			(150., "1. "),
			(150., "> "),
			(150., ">"),
			(150., "- text\n\n  "),
			(150., "> - "),
			(250., "- a\n  - b\n    - "),
			(250., "- a\n\t- b\n\t\t- "),
			(250., "> > > "),
		] {
			let mut app = TestAppContext::single();
			let message = format!("{before}![a](https://a.example/a)");
			let (_, mut cx) = Pane::shown_in(px(width), &sandbox, &message, &mut app);
			let place = cx.debug_bounds("missing image").expect("a box");
			assert!(place.left() > px(0.), "{message}");
			assert!(place.right() <= px(width), "{message}: {place:?}");
			// and it uses most of the room that is there
			assert!(place.right() >= px(width * 0.7), "{message}: {place:?}");
		}
	}

	impl Pane {
		/// an animation where every frame changes a single pixel, which is all that the file has of it
		fn gif(side: u16, frames: usize) -> Vec<u8> {
			let [low, high] = side.to_le_bytes();
			let heading = [b'G', b'I', b'F', b'8', b'9', b'a', low, high, low, high];
			let colors = b"\x80\0\0\0\0\0\xff\xff\xff";
			let frame = b",\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
			[&heading[..], colors, &frame.repeat(frames), b";"].concat()
		}
	}

	#[test]
	fn decode_test_small_animation_never_unfolds_to_more_than_the_largest_single_image() {
		let sandbox = Sandbox::new();
		let still = MessageImages::drawn(&sandbox, Pane::gif(20, 2)).expect("an image");
		assert_eq!(still.frame_count(), 2);
		let most = (MessageImages::LONGEST_SIDE as usize).pow(2) * 4;
		let bomb = Pane::gif(4096, 20);
		assert!(bomb.len() < 400);
		let bytes = MessageImages::drawn(&sandbox, bomb).map_or(0, |image| {
			let frames = (0..image.frame_count()).filter_map(|frame| image.as_bytes(frame));
			frames.map(<[u8]>::len).sum::<usize>()
		});
		assert!(bytes <= most, "{bytes} bytes in memory");
	}

	#[test]
	fn says_too_large_test_jpeg_that_says_it_is_huge_is_refused_before_it_takes_the_memory() {
		let sandbox = Sandbox::new();
		let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.png");
		let file = sandbox.root().join("jpeg");
		let made = Command::new("sips")
			.args(["-s", "format", "jpeg", "--resampleHeightWidth", "20", "40"])
			.args([&icon, Path::new("--out"), &file])
			.output();
		assert!(made.expect("sips runs").status.success());
		let mut bytes = fs::read(file).expect("an image");
		// the size stands behind the start of the frame, its length and its depth
		let frame = bytes.windows(2).position(|pair| pair == [0xff, 0xc0]);
		let frame = frame.expect("a baseline jpeg");
		assert_eq!(bytes[frame + 5..frame + 9], [0, 20, 0, 40]);
		assert!(!MessageImages::says_too_large(ImageFormat::Jpeg, &bytes));
		bytes[frame + 5..frame + 9].copy_from_slice(&[0xff, 0xdc, 0xff, 0xdc]);
		assert!(MessageImages::says_too_large(ImageFormat::Jpeg, &bytes));
	}

	#[test]
	fn draw_test_gif_with_any_byte_changed_or_missing_comes_back() {
		// with everything that a gif can have: colors of its own for a frame, a comment, a name and a delay
		let whole = [
			&Pane::gif(20, 1)[..],
			b"!\xff\x0bNETSCAPE2.0\x03\x01\0\0\0!\xfe\x01a\0!\xf9\x04\0\0\0\0\0",
			b",\0\0\0\0\x01\0\x01\0\x80\0\0\0\xff\xff\xff\x02\x02\x44\x01\0;",
		];
		// the first part ends with the mark of the end, which would hide the others
		let whole = [&whole[0][..whole[0].len() - 1], whole[1], whole[2]].concat();
		let changed = (0..whole.len()).flat_map(|place| {
			let values = [0, 1, 2, 4, 11, 12, 0x21, 0x2c, 0x3b, 0x80, 0xf9, 0xff];
			let whole = &whole;
			let changed = values.map(|value| {
				let mut changed = whole.clone();
				changed[place] = value;
				changed
			});
			changed.into_iter().chain([whole[..place].to_vec()])
		});
		// a whole file whose data mean nothing, for every number of bits that a color can take
		let mut random = Random(0x1234_5678);
		let noise = (0..2000).map(|round| {
			let length = 1 + random.next() as usize % 40;
			let every = (0..=255).collect::<Vec<_>>();
			let data = random.bytes(&every, length);
			let bits = 1 + (round % 11) as u8;
			let heading = b"GIF89a\x08\0\x08\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x08\0\x08\0\0";
			[&heading[..], &[bits, length as u8], &data, b"\0;"].concat()
		});
		let noise = noise.collect::<Vec<_>>();
		let changed = [whole.clone()].into_iter().chain(changed).chain(noise);
		let (sender, receiver) = std::sync::mpsc::channel();
		let files = changed.collect::<Vec<_>>();
		let count = files.len();
		// a decoder that never ends must not keep the test from ending
		thread::spawn(move || {
			let sandbox = Sandbox::new();
			for file in files {
				let drawn = MessageImages::drawn(&sandbox, file.clone());
				let frames = drawn.map(|image| image.frame_count());
				sender.send((file, frames)).ok();
			}
		});
		let mut last = Vec::new();
		for round in 0..count {
			let answer = receiver.recv_timeout(Duration::from_secs(60));
			let Ok((file, frames)) = answer else { panic!("nothing came back after {last:?}") };
			if round == 0 {
				assert_eq!(frames, Some(2));
			}
			last = file;
		}
	}

	#[test]
	fn is_whole_test_jpeg_with_data_behind_its_end_is_whole_and_the_end_of_a_small_picture_in_it_is_none() {
		// a camera puts a small picture before the large one, with an end of its own
		let small = b"\xff\xd8\xff\xe1\0\x06\xff\xd8\xff\xd9";
		let frame = b"\xff\xc0\0\x0b\x08\0\x01\0\x01\x01\x01\x11\0\xff\xda\0\x02\x12\xff\0";
		for (end, expected) in
			[(&b""[..], false), (b"\xff", false), (b"\xff\xd9", true), (b"\xff\xd9 what a phone adds", true)]
		{
			let bytes = [&small[..], frame, end].concat();
			let is_whole = MessageImages::is_whole(ImageFormat::Jpeg, &bytes);
			assert_eq!(is_whole, expected, "{end:?}");
		}
	}

	#[test]
	fn is_whole_test_no_gif_that_another_program_wrote_is_called_broken() {
		let sandbox = Sandbox::new();
		let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.png");
		let file = sandbox.root().join("gif");
		// the largest one has more colors in a row than there are codes
		for side in ["1", "3", "20", "300", "1024"] {
			let made = Command::new("sips")
				.args(["-s", "format", "gif", "--resampleHeightWidth", side, side])
				.args([&icon, Path::new("--out"), &file])
				.output();
			assert!(made.expect("sips runs").status.success());
			let gif = fs::read(&file).expect("an image");
			assert!(MessageImages::is_whole(ImageFormat::Gif, &gif), "{side}");
			let side = side.parse().expect("a number");
			assert_eq!(MessageImages::decoded(&sandbox, gif), Some((side, side)));
		}
	}
}
