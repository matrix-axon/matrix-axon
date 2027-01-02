//! Checking an image before it goes in a pack (ADR 0156 section 5).

use axon_api::StageUploadError;
use axon_core::image_pack::edit::PackUpload;
use image::{ImageDecoder, ImageFormat};

/// The longest side an image may have, which is what readers of packs accept
/// ([`sticker_info`](axon_core::image_pack::sticker_info)).
const MAX_SIDE: u32 = 16_384;

/// Bytes the decoded pixels may take: a 20-megapixel photo fits. Pack images
/// are small, so this is only a bound, and images are checked one at a time.
const MAX_DECODED: u64 = 64 * 1024 * 1024;

/// Recognize a pack image by its bytes, check that it is all there and can be
/// decoded, and read its dimensions as it is shown, turned by its EXIF
/// orientation. The bytes are kept as they are.
pub(crate) fn check_pack_image(bytes: Vec<u8>) -> Result<PackUpload, StageUploadError> {
    let invalid = |reason: &str| StageUploadError::Invalid(format!("pack image: {reason}"));
    let unsupported = || invalid("must be a PNG, JPEG, GIF or WebP image");
    let format = image::guess_format(&bytes).map_err(|_| unsupported())?;
    let (mimetype, whole) = match format {
        ImageFormat::Png => ("image/png", whole_png(&bytes)),
        ImageFormat::Jpeg => ("image/jpeg", whole_jpeg(&bytes)),
        ImageFormat::Gif => ("image/gif", whole_gif(&bytes)),
        ImageFormat::WebP => ("image/webp", whole_webp(&bytes)),
        _ => return Err(unsupported()),
    };
    // Decoding reads an animation's first frame only, and forgives some
    // missing data, so it does not show this.
    if whole.is_none() {
        return Err(invalid("is incomplete or damaged"));
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(&bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODED);
    reader.limits(limits.clone());
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| invalid("is damaged, or over 16,384 pixels a side"))?;
    let (width, height) = decoder.dimensions();
    if [width, height]
        .iter()
        .any(|side| !(1..=MAX_SIDE).contains(side))
    {
        return Err(invalid("must be 1 to 16,384 pixels a side"));
    }
    // A broken EXIF block only costs the turn, never the image.
    let turned = decoder
        .orientation()
        .is_ok_and(crate::send_thumbnail::swaps_sides);
    // As `ImageReader::decode` does: the pixels count against the cap, and the
    // decoder gets what is left.
    limits
        .reserve(decoder.total_bytes())
        .map_err(|_| invalid("has too many pixels"))?;
    decoder
        .set_limits(limits)
        .map_err(|_| invalid("has too many pixels"))?;
    image::DynamicImage::from_decoder(decoder).map_err(|_| invalid("is damaged"))?;
    let (width, height) = if turned {
        (height, width)
    } else {
        (width, height)
    };
    Ok(PackUpload {
        bytes,
        mimetype,
        width,
        height,
    })
}

/// Take `count` bytes off the front, or `None` if there are fewer.
fn take<'a>(data: &mut &'a [u8], count: usize) -> Option<&'a [u8]> {
    let (taken, rest) = data.split_at_checked(count)?;
    *data = rest;
    Some(taken)
}

fn byte(data: &mut &[u8]) -> Option<u8> {
    take(data, 1).map(|taken| taken[0])
}

/// Every chunk up to and including the one that ends the image.
fn whole_png(mut data: &[u8]) -> Option<()> {
    take(&mut data, 8)?;
    loop {
        let length = u32::from_be_bytes(take(&mut data, 4)?.try_into().ok()?);
        let kind = take(&mut data, 4)?;
        take(&mut data, usize::try_from(length).ok()?)?;
        take(&mut data, 4)?;
        if kind == b"IEND" {
            return Some(());
        }
    }
}

/// Every segment and scan up to the end-of-image marker. Cameras append other
/// data after it.
fn whole_jpeg(mut data: &[u8]) -> Option<()> {
    take(&mut data, 2)?;
    loop {
        if byte(&mut data)? != 0xff {
            return None;
        }
        let mut marker = byte(&mut data)?;
        while marker == 0xff {
            marker = byte(&mut data)?;
        }
        match marker {
            0xd9 => return Some(()),
            0x01 | 0xd0..=0xd7 => continue,
            _ => {}
        }
        let length = u16::from_be_bytes(take(&mut data, 2)?.try_into().ok()?);
        take(&mut data, usize::from(length).checked_sub(2)?)?;
        if marker == 0xda {
            // Scan data runs to the next marker. In it, 0xff 0x00 is a data
            // byte and 0xff 0xd0 to 0xff 0xd7 are restarts.
            let end = data
                .windows(2)
                .position(|pair| pair[0] == 0xff && !matches!(pair[1], 0 | 0xd0..=0xd7))?;
            take(&mut data, end)?;
        }
    }
}

/// Every block, and so every frame, up to the trailer.
fn whole_gif(mut data: &[u8]) -> Option<()> {
    fn colors(data: &mut &[u8], flags: u8) -> Option<()> {
        if flags & 0x80 != 0 {
            take(data, 3 << ((flags & 7) + 1))?;
        }
        Some(())
    }
    fn blocks(data: &mut &[u8]) -> Option<()> {
        loop {
            match byte(data)? {
                0 => return Some(()),
                length => take(data, usize::from(length))?,
            };
        }
    }
    let flags = take(&mut data, 13)?[10];
    colors(&mut data, flags)?;
    loop {
        match byte(&mut data)? {
            0x3b => return Some(()),
            0x21 => {
                byte(&mut data)?;
            }
            0x2c => {
                let flags = take(&mut data, 9)?[8];
                colors(&mut data, flags)?;
                byte(&mut data)?;
            }
            _ => return None,
        }
        blocks(&mut data)?;
    }
}

/// As many bytes as the file says it has.
fn whole_webp(mut data: &[u8]) -> Option<()> {
    take(&mut data, 4)?;
    let length = u32::from_le_bytes(take(&mut data, 4)?.try_into().ok()?);
    take(&mut data, usize::try_from(length).ok()?).map(drop)
}

#[cfg(test)]
mod tests {
    use axon_api::StageUploadError;
    use image::{DynamicImage, Frame, ImageFormat, RgbaImage};

    use super::check_pack_image;

    fn encoded(format: ImageFormat, width: u32, height: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        // Uneven pixels, so that the image data is not one short run.
        let pixels = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x * 37 + y * 11) as u8, (x * y) as u8, (x ^ y) as u8])
        });
        DynamicImage::ImageRgb8(pixels)
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    fn animated_gif() -> Vec<u8> {
        let mut out = Vec::new();
        image::codecs::gif::GifEncoder::new(&mut out)
            .encode_frames((0..3).map(|n| {
                Frame::new(RgbaImage::from_fn(9, 9, |x, y| {
                    image::Rgba([(x * 20 + n) as u8, (y * 20) as u8, 0, 255])
                }))
            }))
            .unwrap();
        out
    }

    fn refused(bytes: &[u8]) -> bool {
        matches!(
            check_pack_image(bytes.to_vec()),
            Err(StageUploadError::Invalid(_))
        )
    }

    const FORMATS: [(ImageFormat, &str); 4] = [
        (ImageFormat::Png, "image/png"),
        (ImageFormat::Jpeg, "image/jpeg"),
        (ImageFormat::Gif, "image/gif"),
        (ImageFormat::WebP, "image/webp"),
    ];

    #[test]
    fn a_pack_image_is_recognized_and_measured_by_its_bytes() {
        for (format, mimetype) in FORMATS {
            let bytes = encoded(format, 5, 3);
            let image = check_pack_image(bytes.clone()).unwrap();
            assert_eq!(
                (image.mimetype, image.width, image.height),
                (mimetype, 5, 3)
            );
            assert_eq!(image.bytes, bytes, "the file is kept as it is");
        }
        let widest = encoded(ImageFormat::Png, 16_384, 1);
        assert_eq!(check_pack_image(widest).unwrap().width, 16_384);
        for (what, bytes) in [
            ("too wide", encoded(ImageFormat::Png, 16_385, 1)),
            ("another format", b"BM\x3a\0\0\0\0\0\0\0\x36\0\0\0".to_vec()),
            ("SVG", b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec()),
            ("empty", Vec::new()),
        ] {
            assert!(refused(&bytes), "{what}");
        }
    }

    /// Wherever it stops: a decoder alone accepts some of these, and for an
    /// animation all that come after the first frame.
    #[test]
    fn a_pack_image_cut_short_anywhere_is_refused() {
        let mut files: Vec<_> = FORMATS
            .iter()
            .map(|(format, mimetype)| (*mimetype, encoded(*format, 23, 17)))
            .collect();
        files.push(("animated image/gif", animated_gif()));
        for (what, bytes) in files {
            assert!(!refused(&bytes), "{what} in full");
            for length in 0..bytes.len() {
                assert!(
                    refused(&bytes[..length]),
                    "{what}: {length} of {} bytes",
                    bytes.len()
                );
            }
        }
    }

    /// Everything is there, and the image data itself is broken.
    #[test]
    fn a_pack_image_that_does_not_decode_is_refused() {
        let mut png = encoded(ImageFormat::Png, 23, 17);
        let data = png.windows(4).position(|kind| kind == b"IDAT").unwrap() + 4;
        png[data + 20] ^= 0xff;
        assert!(super::whole_png(&png).is_some());
        assert!(refused(&png));
    }

    #[test]
    fn what_follows_a_whole_image_does_not_matter() {
        for (format, mimetype) in FORMATS {
            let mut bytes = encoded(format, 5, 3);
            bytes.extend(b"appended by a camera");
            assert!(!refused(&bytes), "{mimetype}");
        }
    }

    /// A file of a few kilobytes can name more pixels than are worth decoding.
    #[test]
    fn a_pack_image_with_too_many_pixels_is_refused() {
        let blank = |width, height| {
            let mut out = std::io::Cursor::new(Vec::new());
            DynamicImage::new_luma8(width, height)
                .write_to(&mut out, ImageFormat::Png)
                .unwrap();
            out.into_inner()
        };
        assert!(!refused(&blank(6000, 4000)));
        assert!(refused(&blank(9000, 9000)));
    }
}
