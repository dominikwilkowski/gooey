use {super::message_images::MessageImages, gpui::ImageFormat};

/// what a file says about itself in its first bytes, for the kinds of images that are kept in a repository and
/// that no message loads from the web
pub(super) struct ImageHeading;

impl ImageHeading {
	/// how long the parts at the start of a bmp are that name its size, of which this tells one from any other file
	/// that begins with the same two letters
	const DIB: [u32; 6] = [12, 40, 52, 56, 108, 124];

	/// the kind of an image by its first bytes, because a name can say anything
	pub fn format(bytes: &[u8]) -> Option<ImageFormat> {
		let format = match bytes {
			[b'B', b'M', ..] if Self::DIB.contains(&Self::little(bytes, 14, 4)?) => ImageFormat::Bmp,
			[b'I', b'I', 42, 0, ..] | [b'M', b'M', 0, 42, ..] => ImageFormat::Tiff,
			[0, 0, 1, 0, ..] if Self::ico_size(bytes).is_some() => ImageFormat::Ico,
			_ => MessageImages::format(bytes)?,
		};
		Some(format)
	}

	/// the width and the height that a file says it has, and never less than what is decoded of it
	pub fn size(format: ImageFormat, bytes: &[u8]) -> Option<(u32, u32)> {
		match format {
			ImageFormat::Bmp => Self::dib_size(bytes.get(14..)?),
			ImageFormat::Ico => Self::ico_size(bytes),
			ImageFormat::Tiff => Self::tiff_size(bytes),
			_ => None,
		}
	}

	pub(super) fn little(bytes: &[u8], place: usize, length: usize) -> Option<u32> {
		let bytes = bytes.get(place..place.checked_add(length)?)?;
		let bytes = bytes.iter().rev();
		Some(bytes.fold(0, |number, byte| number << 8 | u32::from(*byte)))
	}

	fn dib_size(heading: &[u8]) -> Option<(u32, u32)> {
		let side = |place, length| Self::little(heading, place, length);
		Some(match side(0, 4)? {
			12 => (side(4, 2)?, side(6, 2)?),
			// a height below zero says that the lines go from the top down
			_ => (side(4, 4)?, side(8, 4)?.cast_signed().unsigned_abs()),
		})
	}

	/// the largest sides of all images in the file, because which one is drawn is up to the decoder
	fn ico_size(bytes: &[u8]) -> Option<(u32, u32)> {
		let count = usize::try_from(Self::little(bytes, 4, 2)?).ok()?;
		let sizes = (0..count).map(|image| {
			let start = usize::try_from(Self::little(bytes, 6 + image * 16 + 12, 4)?).ok()?;
			let image = bytes.get(start..)?;
			match MessageImages::format(image) {
				Some(ImageFormat::Png) => {
					let side = |place| Some(Self::little(image, place, 4)?.swap_bytes());
					Some((side(16)?, side(20)?))
				}
				// each line of pixels has one that says where it is transparent
				_ => Self::dib_size(image).map(|(width, height)| (width, height.div_ceil(2))),
			}
		});
		let sizes = sizes.collect::<Option<Vec<_>>>()?.into_iter();
		sizes.reduce(|one, other| (one.0.max(other.0), one.1.max(other.1)))
	}

	/// the size that stands in the list of entries of the first image, where the largest counts if one is there twice
	fn tiff_size(bytes: &[u8]) -> Option<(u32, u32)> {
		let number = |place: usize, length: usize| {
			let number = Self::little(bytes, place, length)?;
			Some(match (bytes.first()?, length) {
				(b'I', _) => number,
				(_, 2) => number.swap_bytes() >> 16,
				_ => number.swap_bytes(),
			})
		};
		let list = usize::try_from(number(4, 4)?).ok()?;
		let count = usize::try_from(number(list, 2)?).ok()?;
		let side = |wanted: u32| {
			let entries = (0..count).map(|entry| list.saturating_add(2 + entry * 12));
			let entries = entries.filter(|entry| number(*entry, 2) == Some(wanted));
			let sides = entries.map(|entry| match number(entry + 2, 2)? {
				3 => number(entry + 8, 2),
				4 => number(entry + 8, 4),
				_ => None,
			});
			sides.collect::<Option<Vec<_>>>()?.into_iter().max()
		};
		Some((side(256)?, side(257)?))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::ImageHeading,
		crate::sandbox::{Random, Sandbox},
		gpui::{Image, ImageFormat, SvgRenderer},
		std::{fs, path::Path, process::Command, sync::Arc},
	};

	impl ImageHeading {
		/// the icon of the app as another kind of image
		pub fn made(sandbox: &Sandbox, format: &str, height: &str, width: &str) -> Vec<u8> {
			let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.png");
			let file = sandbox.root().join("made");
			let made = Command::new("sips")
				.args(["-s", "format", format, "--resampleHeightWidth", height, width])
				.args([&icon, Path::new("--out"), &file])
				.output();
			assert!(made.expect("sips runs").status.success(), "{format}");
			fs::read(file).expect("an image")
		}

		fn tiff(entries: &[[u8; 12]]) -> Vec<u8> {
			let mut file = Vec::from(b"MM\0\x2a\0\0\0\x08");
			file.extend((entries.len() as u16).to_be_bytes());
			file.extend(entries.concat());
			file
		}
	}

	#[test]
	fn size_test_every_kind_says_the_size_that_it_is_decoded_to() {
		let sandbox = Sandbox::new();
		for (name, format, height, width) in [
			("bmp", ImageFormat::Bmp, "20", "40"),
			("tiff", ImageFormat::Tiff, "20", "40"),
			("com.microsoft.ico", ImageFormat::Ico, "32", "32"),
		] {
			let bytes = ImageHeading::made(&sandbox, name, height, width);
			assert_eq!(ImageHeading::format(&bytes), Some(format), "{name}");
			let (width, height) = ImageHeading::size(format, &bytes).expect(name);
			let image = Image::from_bytes(format, bytes);
			let drawn = image.to_image_data(SvgRenderer::new(Arc::new(()))).expect(name);
			let size = drawn.size(0).map(u32::from);
			assert_eq!((width, height), (size.width, size.height), "{name}");
		}
	}

	#[test]
	fn format_test_files_that_only_begin_like_an_image_are_none() {
		let sandbox = Sandbox::new();
		for (bytes, expected) in [
			(&b"BM is a word that a text can begin with"[..], None),
			(b"BM", None),
			(b"\0\0\x01\0", None),
			// no image in it
			(b"\0\0\x01\0\0\0", None),
			// one that is said to be behind the end
			(b"\0\0\x01\0\x01\0\x10\x10\0\0\x01\0\x20\0\0\x01\0\0\xff\xff\xff\xff", None),
			(b"II*\0", Some(ImageFormat::Tiff)),
			(b"MM\0*", Some(ImageFormat::Tiff)),
			(b"MM*\0", None),
			(b"GIF89a..", Some(ImageFormat::Gif)),
			(b"", None),
		] {
			assert_eq!(ImageHeading::format(bytes), expected, "{bytes:?}");
		}
		let bmp = ImageHeading::made(&sandbox, "bmp", "1", "1");
		assert_eq!(ImageHeading::format(&bmp[..18]), Some(ImageFormat::Bmp));
	}

	#[test]
	fn size_test_file_that_names_two_sizes_never_hides_the_larger_one() {
		let entry = |tag: u16, kind: u16, value: [u8; 4]| {
			let [tag, kind] = [tag, kind].map(u16::to_be_bytes);
			let mut entry = [0; 12];
			entry[..2].copy_from_slice(&tag);
			entry[2..4].copy_from_slice(&kind);
			entry[7] = 1;
			entry[8..].copy_from_slice(&value);
			entry
		};
		let size = |entries: &[[u8; 12]]| ImageHeading::size(ImageFormat::Tiff, &ImageHeading::tiff(entries));
		let height = entry(257, 3, [0, 7, 0, 0]);
		let small = entry(256, 3, [0, 9, 0, 0]);
		let large = entry(256, 4, [0, 1, 0, 0]);
		assert_eq!(size(&[small, height]), Some((9, 7)));
		assert_eq!(size(&[small, large, height]), Some((65536, 7)));
		assert_eq!(size(&[large, small, height]), Some((65536, 7)));
		// a side that is written in another way, or not at all
		assert_eq!(size(&[small, entry(256, 16, [0; 4]), height]), None);
		assert_eq!(size(&[small]), None);
		// an icon whose png is larger than the list of the icon says
		let mut icon = Vec::from(b"\0\0\x01\0\x01\0\x10\x10\0\0\x01\0\x20\0\x20\0\0\0\x16\0\0\0");
		icon.extend(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\x01\0\0\0\0\0\x05");
		assert_eq!(ImageHeading::size(ImageFormat::Ico, &icon), Some((65536, 5)));
	}

	#[test]
	fn size_test_heading_of_a_bmp_with_its_lines_from_the_top_and_of_an_old_one() {
		let bmp = |heading: &[u8]| [&b"BM"[..], &[0; 12], heading].concat();
		let new = [&40u32.to_le_bytes()[..], &[3, 0, 0, 0], &(-5i32).to_le_bytes()].concat();
		let old = [&12u32.to_le_bytes()[..], &[3, 1, 5, 0]].concat();
		let size = |heading: &[u8]| ImageHeading::size(ImageFormat::Bmp, &bmp(heading));
		assert_eq!(size(&new), Some((3, 5)));
		assert_eq!(size(&old), Some((259, 5)));
		assert_eq!(size(&new[..11]), None);
	}

	#[test]
	fn format_test_no_bytes_at_all_make_it_panic() {
		let mut random = Random(0x1234_5678);
		let starts: [&[u8]; 5] = [
			b"BM",
			b"II*\0",
			b"MM\0*",
			b"\0\0\x01\0",
			b"\0\0\x01\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\x16\0\0\0\x89PNG\r\n\x1a\n",
		];
		for round in 0..20_000 {
			let length = random.next() as usize % 80;
			let alphabet = [0, 1, 2, 3, 4, 8, 12, 40, 255];
			let bytes = [starts[round % starts.len()], &random.bytes(&alphabet, length)].concat();
			ImageHeading::format(&bytes);
			for format in [ImageFormat::Bmp, ImageFormat::Tiff, ImageFormat::Ico] {
				ImageHeading::size(format, &bytes);
			}
		}
	}
}
