//! Puts ICC profiles into WebP and AVIF files, because ffmpeg does not.
//!
//! Without its profile, a photo in Display P3 or Adobe RGB looks pale.

use std::{
    io::{self, Read},
    ops::Range,
    path::{Path, PathBuf},
};

use tokio::task::spawn_blocking;

use super::{ImageFormat, InputFormat, MediaError, header, open_made_file};

/// The largest profile that an output gets. Those of printers have up to about 1 MB, and
/// those of cameras and screens less than 10 KB.
pub const MAX_BYTES: usize = 2 << 20;

/// Returns a file with a profile, given both, or `None` when it does not understand the file.
/// Changes the file in place, because a second copy of a large one would double the memory.
pub type AddProfile = fn(Vec<u8>, &[u8]) -> Option<Vec<u8>>;

/// How to add a profile to a format, unless ffmpeg does it.
pub fn adder(format: ImageFormat) -> Option<AddProfile> {
    match format {
        ImageFormat::Webp => Some(with_webp_profile),
        ImageFormat::Avif => Some(with_avif_profile),
        ImageFormat::Jpeg | ImageFormat::Png => None,
    }
}

/// Copies the profile of a JPEG file into other files made by ffmpeg, which must not have
/// more than `max_bytes` each. Leaves them as they are when the profile is too large.
pub async fn copy(
    from: PathBuf,
    files: Vec<PathBuf>,
    add_profile: AddProfile,
    max_bytes: u64,
) -> Result<(), MediaError> {
    spawn_blocking(move || {
        let failed = || MediaError::Failed("cannot keep the color profile of the image".to_owned());
        // The profile and a few pixels.
        let Some(carrier) = read(&from, 2 * MAX_BYTES as u64)? else {
            return Ok(());
        };
        let profile = jpeg_profile(&carrier).ok_or_else(failed)?;
        if profile.len() > MAX_BYTES {
            return Ok(());
        }
        for path in files {
            let file = read(&path, max_bytes)?.ok_or_else(failed)?;
            std::fs::write(path, add_profile(file, &profile).ok_or_else(failed)?)?;
        }
        Ok(())
    })
    .await
    .map_err(io::Error::other)?
}

/// Returns `None` when a file made by ffmpeg has more than `max_bytes`.
fn read(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, MediaError> {
    let mut bytes = Vec::new();
    let length = open_made_file(path)?
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)?;
    Ok((length as u64 <= max_bytes).then_some(bytes))
}

/// Joins the parts of the profile, which ffmpeg writes in order.
fn jpeg_profile(file: &[u8]) -> Option<Vec<u8>> {
    const START_OF_SCAN: u8 = 0xda;

    let mut profile = Vec::new();
    let mut rest = file.strip_prefix(b"\xff\xd8")?;
    while let [0xff, marker, high, low, ..] = *rest
        && marker != START_OF_SCAN
    {
        let length = usize::from(u16::from_be_bytes([high, low]));
        let (segment, next) = rest.split_at_checked(2 + length)?;
        if let Some(part) = segment.get(4..)?.strip_prefix(b"ICC_PROFILE\0") {
            // After the number of the part and how many there are.
            profile.extend(part.get(2..)?);
        }
        rest = next;
    }
    (!profile.is_empty()).then_some(profile)
}

fn with_webp_profile(mut file: Vec<u8>, profile: &[u8]) -> Option<Vec<u8>> {
    const HAS_PROFILE: u8 = 0x20;

    let chunks = file
        .strip_prefix(b"RIFF")?
        .get(4..)?
        .strip_prefix(b"WEBP")?;
    let (mut extended, replaced) = if let Some(extended) = chunks.first_chunk::<18>()
        && extended.starts_with(b"VP8X")
    {
        (*extended, 12..30)
    } else {
        // The short form of the format has no place for a profile.
        let (width, height) =
            header::declared_size(&mut io::Cursor::new(&file), InputFormat::Webp).ok()??;
        let mut extended = *b"VP8X\x0a\0\0\0\0\0\0\0\0\0\0\0\0\0";
        extended[12..15].copy_from_slice(&(width - 1).to_le_bytes()[..3]);
        extended[15..].copy_from_slice(&(height - 1).to_le_bytes()[..3]);
        (extended, 12..12)
    };
    extended[8] |= HAS_PROFILE;

    let mut start = extended.to_vec();
    start.extend(b"ICCP");
    start.extend(u32::try_from(profile.len()).ok()?.to_le_bytes());
    start.extend(profile);
    start.resize(start.len().next_multiple_of(2), 0);
    file.splice(replaced, start);
    let length = u32::try_from(file.len() - 8).ok()?;
    file[4..8].copy_from_slice(&length.to_le_bytes());
    Some(file)
}

/// Replaces the color box, which moves the images behind it.
fn with_avif_profile(mut file: Vec<u8>, profile: &[u8]) -> Option<Vec<u8>> {
    // The size and type of a box, and for some boxes a version and flags.
    const HEADER: usize = 8;
    const LONG_HEADER: usize = 12;

    let metadata = find_box(&file, 0..file.len(), b"meta")?;
    let inside = metadata.start + LONG_HEADER..metadata.end;
    let locations = find_box(&file, inside.clone(), b"iloc")?;
    let properties = find_box(&file, inside, b"iprp")?;
    let list = find_box(&file, properties.start + HEADER..properties.end, b"ipco")?;
    let color = find_box(&file, list.start + HEADER..list.end, b"colr")?;

    let mut profile_box = u32::try_from(HEADER + 4 + profile.len())
        .ok()?
        .to_be_bytes()
        .to_vec();
    profile_box.extend(b"colrprof");
    profile_box.extend(profile);
    let growth = u32::try_from(profile_box.len().checked_sub(color.len())?).ok()?;

    // ffmpeg writes a table of 14 bytes for each image, with the offset in the file at 6.
    let table = file.get(locations.start + LONG_HEADER..locations.end)?;
    let count = table.strip_prefix(b"\x44\0")?.first_chunk()?;
    let count = usize::from(u16::from_be_bytes(*count));
    let first_offset = locations.start + LONG_HEADER + 4 + 6;
    let offsets = (0..count).map(|image| first_offset + image * 14);

    for at in [metadata.start, properties.start, list.start]
        .into_iter()
        .chain(offsets)
    {
        let number = file.get_mut(at..)?.first_chunk_mut()?;
        *number = u32::from_be_bytes(*number)
            .checked_add(growth)?
            .to_be_bytes();
    }
    file.splice(color, profile_box);
    Some(file)
}

/// Finds a box between others in a part of the file.
fn find_box(file: &[u8], within: Range<usize>, name: &[u8; 4]) -> Option<Range<usize>> {
    let mut start = within.start;
    while start < within.end {
        let header = file.get(start..)?;
        let length = usize::try_from(u32::from_be_bytes(*header.first_chunk()?)).ok()?;
        let end = start + length;
        if length < 8 || end > within.end {
            return None;
        }
        if header.get(4..8)? == name {
            return Some(start..end);
        }
        start = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const JPEG: &[u8] = include_bytes!("../../tests/e2e/fixtures/display-p3.jpg");
    const WEBP: &[u8] = include_bytes!("../../tests/e2e/fixtures/transparency.webp");
    const AVIF: &[u8] = include_bytes!("../../tests/e2e/fixtures/opaque.avif");

    #[test]
    fn reads_the_profile_of_a_jpeg_file() {
        let profile = jpeg_profile(JPEG).unwrap();
        assert_eq!(profile.len(), 508);
        assert_eq!(&profile[36..40], b"acsp");
    }

    /// The start of a JPEG file with a profile in these parts.
    fn jpeg(parts: &[&[u8]]) -> Vec<u8> {
        let mut file = b"\xff\xd8".to_vec();
        for part in parts {
            let length = u16::try_from(16 + part.len()).unwrap();
            file.extend(b"\xff\xe2");
            file.extend(length.to_be_bytes());
            // The number of the part and how many there are are not used.
            file.extend(b"ICC_PROFILE\0\0\0");
            file.extend(*part);
        }
        file.extend(b"\xff\xda");
        file
    }

    #[test]
    fn joins_the_parts_of_a_long_profile() {
        let file = jpeg(&[b"ab", b"c"]);
        assert_eq!(jpeg_profile(&file).unwrap(), b"abc");
        assert_eq!(jpeg_profile(&jpeg(&[])), None);
        assert_eq!(jpeg_profile(&file[..20]), None);
    }

    #[tokio::test]
    async fn leaves_out_a_profile_that_is_too_large() {
        let directory = tempfile::tempdir().unwrap();
        let [from, output] = ["profile.jpg", "file.webp"].map(|name| directory.path().join(name));
        let part = [7; 60_000];
        for (parts, is_added) in [(1, true), (50, false), (100, false)] {
            std::fs::write(&from, jpeg(&vec![part.as_slice(); parts])).unwrap();
            std::fs::write(&output, WEBP).unwrap();
            let copied = copy(
                from.clone(),
                vec![output.clone()],
                with_webp_profile,
                10_000,
            );
            copied.await.unwrap();
            let is_changed = std::fs::read(&output).unwrap() != WEBP;
            assert_eq!(is_changed, is_added, "{parts} parts");
        }
    }

    #[test]
    fn adds_a_profile_to_webp() {
        let file = with_webp_profile(WEBP.to_vec(), b"abc").unwrap();
        assert_eq!(
            u32::from_le_bytes(*file[4..].first_chunk().unwrap()),
            u32::try_from(file.len() - 8).unwrap()
        );
        // It had transparency already.
        assert_eq!(
            file[..30],
            [
                &WEBP[..4],
                &file[4..8],
                &WEBP[8..20],
                b"\x30",
                &WEBP[21..30]
            ]
            .concat()
        );
        assert_eq!(&file[30..42], b"ICCP\x03\0\0\0abc\0");
        assert_eq!(file[42..], WEBP[30..]);
    }

    #[test]
    fn extends_the_short_form_of_webp() {
        let short = b"RIFF\x16\0\0\0WEBPVP8 \x0a\0\0\0\x30\x01\0\x9d\x01\x2a\x80\x02\xe0\x01";
        assert_eq!(
            with_webp_profile(short.to_vec(), b"ab").unwrap(),
            [
                b"RIFF\x32\0\0\0WEBP".as_slice(),
                b"VP8X\x0a\0\0\0\x20\0\0\0\x7f\x02\0\xdf\x01\0",
                b"ICCP\x02\0\0\0ab",
                &short[12..],
            ]
            .concat()
        );
        assert_eq!(with_webp_profile(b"RIFF\0\0\0\0WEBP".to_vec(), b"ab"), None);
    }

    #[test]
    fn replaces_the_colors_of_avif_and_moves_the_image() {
        let profile = [7; 100];
        let file = with_avif_profile(AVIF.to_vec(), &profile).unwrap();
        let growth = 12 + profile.len() - 19;
        assert_eq!(file.len(), AVIF.len() + growth);

        let boxes = |file: &[u8]| {
            let metadata = find_box(file, 0..file.len(), b"meta").unwrap();
            let image = find_box(file, 0..file.len(), b"mdat").unwrap();
            let locations = find_box(file, metadata.start + 12..metadata.end, b"iloc")
                .unwrap()
                .start;
            let offset = u32::from_be_bytes(*file[locations + 22..].first_chunk().unwrap());
            (image.start, usize::try_from(offset).unwrap())
        };
        let ((old_image, old_offset), (image, offset)) = (boxes(AVIF), boxes(&file));
        assert_eq!(image, old_image + growth);
        assert_eq!(offset, old_offset + growth);
        assert_eq!(file[image..], AVIF[old_image..]);
        let color = file
            .windows(8)
            .position(|bytes| bytes == b"colrprof")
            .unwrap();
        assert_eq!(file[color + 8..][..profile.len()], profile);
    }

    #[test]
    fn refuses_avif_files_it_does_not_understand() {
        for length in 0..AVIF.len() {
            let _ = with_avif_profile(AVIF[..length].to_vec(), &[7; 100]);
        }
        assert_eq!(
            with_avif_profile(b"\0\0\0\x10ftypavif\0\0\0\0".to_vec(), b"abc"),
            None
        );
        assert_eq!(with_avif_profile(b"\0\0\0\0meta".to_vec(), b"abc"), None);
    }
}
