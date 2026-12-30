use {
	super::message_images::MessageImages,
	gpui::{AppContext, Context, Image, ImageFormat, RenderImage, SvgRenderer, Task},
	std::{
		fmt::{self, Display, Formatter},
		sync::{Arc, OnceLock},
	},
};

/// one picture in place of the two versions of a changed image: black where both look the same, and the
/// brighter the further they are apart, in their colors or in how much of them is there
pub(super) struct ImageDifference {
	/// written by the work and read by the view, so nobody has to find the image again in the view that shows it
	picture: Arc<OnceLock<Result<Arc<RenderImage>, Unmade>>>,
	/// how many pixels the picture holds in memory, which count from before it is there
	pixels: u64,
	/// ends with the image, so another file or commit drops the work
	_working: Task<()>,
}

/// why there is no picture of a difference
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unmade {
	TooLarge,
	Failed,
}

impl Display for Unmade {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::TooLarge => "The difference is too large to show",
			Self::Failed => "The difference can't be shown",
		})
	}
}

/// the first frame of an image, which is all of it that is compared
struct Frame<'a> {
	bytes: &'a [u8],
	width: usize,
	height: usize,
}

impl<'a> Frame<'a> {
	fn of(image: &'a RenderImage) -> Self {
		let size = image.size(0).map(|side| u32::from(side) as usize);
		Self { bytes: image.as_bytes(0).unwrap_or_default(), width: size.width, height: size.height }
	}

	/// a pixel on black as blue, green, red and how much of it is there, which is nothing outside the image
	fn at(&self, column: usize, row: usize) -> [u8; 4] {
		let is_inside = column < self.width && row < self.height;
		let pixel = self.bytes.get((row * self.width + column) * 4..);
		let pixel = pixel.filter(|_| is_inside).and_then(<[u8]>::first_chunk);
		let [blue, green, red, alpha] = pixel.copied().unwrap_or_default();
		let on_black = |color: u8| ((u16::from(color) * u16::from(alpha) + 127) / 255) as u8;
		[on_black(blue), on_black(green), on_black(red), alpha]
	}
}

impl ImageDifference {
	/// starts to work out where two images differ, with both at the top left
	/// the picture is as large as the larger one in each direction, and none is made that has more pixels than
	/// one image may have or than there is room for
	pub fn of<Owner: 'static>(
		old: &Arc<RenderImage>,
		new: &Arc<RenderImage>,
		room: u64,
		cx: &mut Context<Owner>,
	) -> Self {
		let (width, height) = Self::size(&Frame::of(old), &Frame::of(new));
		let pixels = width as u64 * height as u64;
		let fits = pixels <= room.min(MessageImages::MOST_PIXELS);
		let picture = Arc::new(OnceLock::new());
		let (made, renderer) = (Arc::clone(&picture), cx.svg_renderer());
		let (old, new) = (Arc::clone(old), Arc::clone(new));
		let work = cx.background_spawn(async move {
			let drawn = match fits {
				true => Self::drawn(&old, &new, renderer).await,
				false => Err(Unmade::TooLarge),
			};
			made.set(drawn).ok();
		});
		let working = cx.spawn(async move |view, cx| {
			work.await;
			view.update(cx, |_, cx| cx.notify()).ok();
		});
		Self {
			picture,
			pixels: match fits {
				true => pixels,
				false => 0,
			},
			_working: working,
		}
	}

	/// the picture once it is there, or why there is none, and nothing while both versions still show
	pub fn picture(&self) -> Option<&Result<Arc<RenderImage>, Unmade>> {
		self.picture.get()
	}

	pub fn pixels(&self) -> u64 {
		self.pixels
	}

	fn size(old: &Frame, new: &Frame) -> (usize, usize) {
		(old.width.max(new.width), old.height.max(new.height))
	}

	async fn drawn(old: &RenderImage, new: &RenderImage, renderer: SvgRenderer) -> Result<Arc<RenderImage>, Unmade> {
		let file = Self::file(&Frame::of(old), &Frame::of(new)).await;
		let image = Image::from_bytes(ImageFormat::Pnm, file);
		image.to_image_data(renderer).map_err(|_| Unmade::Failed)
	}

	/// the picture as a file of plain pixels, which is the only way to hand gpui pixels that no file held
	/// the frames of its own images can't be named without another crate
	async fn file(old: &Frame<'_>, new: &Frame<'_>) -> Vec<u8> {
		let (width, height) = Self::size(old, new);
		let heading = format!("P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n");
		let mut file = heading.into_bytes();
		file.reserve_exact(width * height * 4);
		for row in 0..height {
			for column in 0..width {
				file.extend(Self::pixel(old.at(column, row), new.at(column, row)));
			}
			// where the work ends once nobody waits for the picture
			smol::future::yield_now().await;
		}
		file
	}

	/// how far two pixels are apart, as red, green, blue and without any transparency
	/// a change of the transparency lights all colors, because a black line that moved over a clear ground would
	/// be black on black otherwise
	fn pixel(old: [u8; 4], new: [u8; 4]) -> [u8; 4] {
		let transparency = old[3].abs_diff(new[3]);
		let color = |place: usize| old[place].abs_diff(new[place]).max(transparency);
		[color(2), color(1), color(0), u8::MAX]
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Frame, ImageDifference, Unmade},
		crate::ui::message_images::MessageImages,
		gpui::{AppContext, Image, ImageFormat, RenderImage, SvgRenderer, TestAppContext},
		std::sync::Arc,
	};

	const RED: [u8; 4] = [255, 0, 0, 255];
	const CLEAR: [u8; 4] = [0; 4];
	const BLACK: [u8; 4] = [0, 0, 0, 255];
	const WHITE: [u8; 4] = [255; 4];

	impl ImageDifference {
		/// an image of this width whose pixels are red, green, blue and how much of them is there
		pub fn image(width: usize, pixels: &[[u8; 4]]) -> Arc<RenderImage> {
			let height = pixels.len() / width;
			let heading = format!("P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n");
			let file = [heading.as_bytes(), pixels.as_flattened()].concat();
			let image = Image::from_bytes(ImageFormat::Pnm, file);
			let renderer = SvgRenderer::new(Arc::new(()));
			image.to_image_data(renderer).expect("an image")
		}

		/// the width of the picture of what differs between two images, and its pixels as red, green, blue and
		/// how much of them is there
		fn between(old: &RenderImage, new: &RenderImage) -> (usize, Vec<[u8; 4]>) {
			let renderer = SvgRenderer::new(Arc::new(()));
			let picture = smol::block_on(Self::drawn(old, new, renderer)).expect("a picture");
			let frame = Frame::of(&picture);
			let (pixels, rest) = frame.bytes.as_chunks::<4>();
			assert!(rest.is_empty());
			assert_eq!(pixels.len(), frame.width * frame.height);
			let pixels = pixels.iter();
			let pixels = pixels.map(|[blue, green, red, alpha]| [*red, *green, *blue, *alpha]);
			(frame.width, pixels.collect())
		}

		/// what a pixel of one color becomes beside a pixel of another one
		fn of_pixels(old: [u8; 4], new: [u8; 4]) -> [u8; 4] {
			let (old, new) = (Self::image(1, &[old]), Self::image(1, &[new]));
			let (width, pixels) = Self::between(&old, &new);
			assert_eq!((width, pixels.len()), (1, 1));
			pixels[0]
		}
	}

	#[test]
	fn drawn_test_same_pixel_is_black_and_each_color_is_as_bright_as_it_is_apart() {
		for same in [RED, WHITE, BLACK, [1, 2, 3, 255]] {
			assert_eq!(ImageDifference::of_pixels(same, same), BLACK, "{same:?}");
		}
		let (one, other) = ([200, 100, 0, 255], [190, 40, 50, 255]);
		assert_eq!(ImageDifference::of_pixels(one, other), [10, 60, 50, 255]);
		// which of them is the old one makes no difference
		assert_eq!(ImageDifference::of_pixels(other, one), [10, 60, 50, 255]);
		assert_eq!(ImageDifference::of_pixels(RED, [0, 0, 255, 255]), [255, 0, 255, 255]);
		assert_eq!(ImageDifference::of_pixels(BLACK, WHITE), WHITE);
	}

	#[test]
	fn drawn_test_pixel_that_became_clear_is_bright_and_what_a_clear_one_hides_counts_for_nothing() {
		// a black line on a clear ground that went away
		assert_eq!(ImageDifference::of_pixels(BLACK, CLEAR), WHITE);
		assert_eq!(ImageDifference::of_pixels(CLEAR, RED), WHITE);
		// and one that moved shows where it was and where it is
		let (was, is) =
			(ImageDifference::image(3, &[BLACK, CLEAR, CLEAR]), ImageDifference::image(3, &[CLEAR, BLACK, CLEAR]));
		let (_, moved) = ImageDifference::between(&was, &is);
		assert_eq!(moved, [WHITE, WHITE, BLACK]);
		// both show nothing, whatever color stands in the file
		assert_eq!(ImageDifference::of_pixels(CLEAR, [255, 255, 255, 0]), BLACK);
		assert_eq!(ImageDifference::of_pixels(CLEAR, CLEAR), BLACK);
		// the same white, of which half shines through in one of them
		let half = ImageDifference::of_pixels(WHITE, [255, 255, 255, 128]);
		assert_eq!(half, [127, 127, 127, 255]);
		let same = [10, 200, 30, 77];
		assert_eq!(ImageDifference::of_pixels(same, same), BLACK);
	}

	#[test]
	fn drawn_test_images_of_two_sizes_meet_at_the_top_left_and_a_pixel_of_only_one_differs_from_none() {
		let gray = [100, 100, 100, 255];
		let wide = ImageDifference::image(3, &[gray, gray, RED]);
		let tall = ImageDifference::image(1, &[gray, RED]);
		let expected = [BLACK, WHITE, WHITE, WHITE, BLACK, BLACK];
		for (old, new) in [(&wide, &tall), (&tall, &wide)] {
			let (width, pixels) = ImageDifference::between(old, new);
			assert_eq!((width, &pixels[..]), (3, &expected[..]));
		}
		// a dot in the middle of a larger image stays where it is
		let mut dotted = [RED; 12];
		dotted[6] = [0, 0, 255, 255];
		let (old, new) = (ImageDifference::image(4, &[RED; 12]), ImageDifference::image(4, &dotted));
		let (width, pixels) = ImageDifference::between(&old, &new);
		let mut expected = [BLACK; 12];
		expected[6] = [255, 0, 255, 255];
		assert_eq!((width, &pixels[..]), (4, &expected[..]));
	}

	#[gpui::test]
	fn of_test_nothing_is_there_until_the_work_is_done_and_then_the_owner_hears_of_it(cx: &mut TestAppContext) {
		let (old, new) = (ImageDifference::image(3, &[RED; 3]), ImageDifference::image(1, &[RED; 2]));
		let owner = cx.new(|_| 0);
		let heard = cx.new(|_| 0);
		heard.update(cx, |_, cx| {
			cx.observe(&owner, |heard, _, _| *heard += 1).detach();
		});
		let difference = owner.update(cx, |_, cx| ImageDifference::of(&old, &new, 6, cx));
		assert!(difference.picture().is_none());
		assert_eq!(difference.pixels(), 6);
		cx.run_until_parked();
		let picture = difference.picture().expect("done");
		let picture = picture.as_ref().expect("a picture");
		assert_eq!(MessageImages::pixels(picture), 6);
		assert_eq!(heard.read_with(cx, |heard, _| *heard), 1);
	}

	#[gpui::test]
	fn of_test_picture_without_room_or_with_more_pixels_than_an_image_may_have_is_not_made(cx: &mut TestAppContext) {
		let owner = cx.new(|_| ());
		let mut made = |old: &Arc<RenderImage>, new: &Arc<RenderImage>, room: u64| {
			let difference = owner.update(cx, |_, cx| ImageDifference::of(old, new, room, cx));
			cx.run_until_parked();
			let picture = difference.picture().expect("done");
			(picture.as_ref().map(|_| ()).map_err(|unmade| *unmade), difference.pixels())
		};
		let (old, new) = (ImageDifference::image(3, &[RED; 3]), ImageDifference::image(1, &[RED; 2]));
		assert_eq!(made(&old, &new, 6), (Ok(()), 6));
		assert_eq!(made(&old, &new, 5), (Err(Unmade::TooLarge), 0));
		assert_eq!(made(&old, &new, 0), (Err(Unmade::TooLarge), 0));
		// two thin images that span a square of 256 million pixels, which nobody may take the memory for
		let side = 16384;
		let (wide, tall) = (ImageDifference::image(side, &vec![RED; side]), ImageDifference::image(1, &vec![RED; side]));
		assert_eq!(made(&wide, &tall, u64::MAX), (Err(Unmade::TooLarge), 0));
		assert_eq!(made(&wide, &wide, u64::MAX), (Ok(()), side as u64));
	}

	#[gpui::test]
	fn of_test_difference_that_is_let_go_never_makes_its_picture(cx: &mut TestAppContext) {
		let image = ImageDifference::image(2, &[RED; 200]);
		let owner = cx.new(|_| ());
		let difference = owner.update(cx, |_, cx| ImageDifference::of(&image, &image, 200, cx));
		let picture = Arc::clone(&difference.picture);
		// the work has begun and is not at its end
		assert!(cx.executor().tick());
		assert!(cx.executor().tick());
		drop(difference);
		cx.run_until_parked();
		assert!(picture.get().is_none());
	}

	#[test]
	fn at_test_frame_that_is_shorter_than_its_size_says_has_nothing_there() {
		let frame = Frame { bytes: &[1, 2, 3, 255, 9, 9], width: 2, height: 2 };
		assert_eq!(frame.at(0, 0), [1, 2, 3, 255]);
		for (column, row) in [(1, 0), (0, 1), (1, 1), (2, 0), (0, 2), (usize::MAX / 8, 1)] {
			assert_eq!(frame.at(column, row), [0; 4], "{column} {row}");
		}
	}

	#[test]
	fn drawn_test_part_that_only_one_image_has_is_a_white_block_whatever_its_colors() {
		let (gray, brown) = ([100, 100, 100, 255], [200, 100, 50, 255]);
		let small = ImageDifference::image(1, &[gray]);
		let large = ImageDifference::image(2, &[gray, brown, RED, BLACK]);
		for (old, new) in [(&small, &large), (&large, &small)] {
			let (width, pixels) = ImageDifference::between(old, new);
			assert_eq!((width, &pixels[..]), (2, &[BLACK, WHITE, WHITE, WHITE][..]));
		}
	}
}
