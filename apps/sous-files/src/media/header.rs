//! Reads the size an image declares, without decoding it.

use std::io::{self, BufRead, ErrorKind, Read, Seek};

use super::InputFormat;

/// A picture has less metadata than this before its size. A malicious file can have a long
/// chain of tiny parts, which would keep a thread busy.
const MAX_JPEG_HEADER_BYTES: u64 = 64 << 20;

/// Returns `None` when the file is not of this format, or is of one whose size only ffprobe
/// can tell.
pub fn declared_size(
    file: &mut (impl BufRead + Seek),
    format: InputFormat,
) -> io::Result<Option<(u32, u32)>> {
    let size = match format {
        InputFormat::Jpeg => jpeg(&mut Read::take(file, MAX_JPEG_HEADER_BYTES)),
        InputFormat::Png => png(file),
        InputFormat::Webp => webp(file),
        InputFormat::Gif => gif(file),
        _ => Ok(None),
    };
    match size {
        // The second one means that the size is beyond the limit above.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::InvalidInput
            ) =>
        {
            Ok(None)
        }
        size => size,
    }
}

/// Goes through the segments up to the frame header, which can follow megabytes of
/// metadata.
fn jpeg(file: &mut (impl BufRead + Seek)) -> io::Result<Option<(u32, u32)>> {
    if read::<2>(file)? != [0xff, 0xd8] {
        return Ok(None);
    }
    loop {
        while read::<1>(file)? != [0xff] {}
        let mut marker = 0xff;
        while marker == 0xff {
            [marker] = read(file)?;
        }
        match marker {
            // Tables that share the range of the frame headers.
            0xc4 | 0xc8 | 0xcc => {}
            0xc0..=0xcf => {
                let [_, _, _, h1, h0, w1, w0] = read(file)?;
                let size = [[w1, w0], [h1, h0]].map(|side| u16::from_be_bytes(side).into());
                return Ok(Some(size.into()));
            }
            // The scan or the end of the image, before any frame header.
            0xd9 | 0xda => return Ok(None),
            _ => {}
        }
        let length = u16::from_be_bytes(read(file)?);
        file.seek_relative(i64::from(length) - 2)?;
    }
}

fn png(file: &mut impl BufRead) -> io::Result<Option<(u32, u32)>> {
    if &read::<8>(file)? != b"\x89PNG\r\n\x1a\n" {
        return Ok(None);
    }
    let [_length, kind] = [read::<4>(file)?, read(file)?];
    // ffmpeg skips chunks before the header, and would then see another size than this one.
    if &kind != b"IHDR" {
        return Ok(None);
    }
    let width = u32::from_be_bytes(read(file)?);
    let height = u32::from_be_bytes(read(file)?);
    Ok(Some((width, height)))
}

fn gif(file: &mut impl BufRead) -> io::Result<Option<(u32, u32)>> {
    let version = read::<6>(file)?;
    if &version != b"GIF87a" && &version != b"GIF89a" {
        return Ok(None);
    }
    let width = u16::from_le_bytes(read(file)?);
    let height = u16::from_le_bytes(read(file)?);
    Ok(Some((width.into(), height.into())))
}

fn webp(file: &mut impl BufRead) -> io::Result<Option<(u32, u32)>> {
    let [riff, _length, form, chunk, _chunk_length] = [
        read::<4>(file)?,
        read(file)?,
        read(file)?,
        read(file)?,
        read(file)?,
    ];
    if &riff != b"RIFF" || &form != b"WEBP" {
        return Ok(None);
    }
    let start = read::<10>(file)?;
    let size = match &chunk {
        b"VP8X" => {
            let side = |at: usize| u32::from_le_bytes([start[at], start[at + 1], start[at + 2], 0]);
            (side(4) + 1, side(7) + 1)
        }
        b"VP8L" => {
            let bits = u32::from_le_bytes([start[1], start[2], start[3], start[4]]);
            ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
        }
        b"VP8 " => {
            let side = |at: usize| u16::from_le_bytes([start[at], start[at + 1]]) & 0x3fff;
            (side(6).into(), side(8).into())
        }
        _ => return Ok(None),
    };
    Ok(Some(size))
}

fn read<const N: usize>(file: &mut impl BufRead) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use InputFormat::{Gif, Jpeg, Png, Webp};

    fn size_of(bytes: &[u8], format: InputFormat) -> Option<(u32, u32)> {
        declared_size(&mut Cursor::new(bytes), format).unwrap()
    }

    #[test]
    fn reads_the_declared_size_of_each_format() {
        let exif = b"\xff\xd8\xff\xe1\0\x06Exif";
        let tables = b"\xff\xc4\0\x04\0\0\xff\xdb\0\x03\0";
        let frame = b"\xff\xff\xc2\0\x11\x08\x02\x58\x03\x20\x03";
        for (bytes, format, size) in [
            (
                [&exif[..], tables, frame].concat().as_slice(),
                Jpeg,
                (800, 600),
            ),
            (
                b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\xea\x60\0\0\xea\x60",
                Png,
                (60_000, 60_000),
            ),
            (b"GIF89a\x80\x02\x68\x01", Gif, (640, 360)),
            (
                b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x10\0\0\0\x7f\x02\0\xdf\x01\0",
                Webp,
                (640, 480),
            ),
            (
                b"RIFF\0\0\0\0WEBPVP8L\x0a\0\0\0\x2f\x7f\xc2\x77\0\0\0\0\0\0",
                Webp,
                (640, 480),
            ),
            (
                b"RIFF\0\0\0\0WEBPVP8 \x0a\0\0\0\x30\x01\0\x9d\x01\x2a\x80\x02\xe0\x01",
                Webp,
                (640, 480),
            ),
        ] {
            assert_eq!(size_of(bytes, format), Some(size), "{format:?} {bytes:?}");
        }
    }

    #[test]
    fn gives_up_on_an_endless_jpeg_header() {
        let length = usize::try_from(MAX_JPEG_HEADER_BYTES).unwrap() + 100;
        let mut file = b"\xff\xd8".to_vec();
        file.extend(
            b"\xff\xe1\xff\xff"
                .iter()
                .chain(&[0; 0xfffd])
                .cycle()
                .take(length),
        );
        assert_eq!(size_of(&file, Jpeg), None);
    }

    #[test]
    fn finds_no_size_in_other_or_cut_files() {
        for format in InputFormat::ALL {
            for bytes in [
                b"".as_slice(),
                b"\xff\xd8\xff\xe1\xff\xffExif",
                b"\xff\xd8\xff\xda\0\x04\0\0\xff\xc0\0\x11\x08\x02\x58\x03\x20",
                b"\x89PNG\r\n\x1a\n\0\0",
                b"\x89PNG\r\n\x1a\n\0\0\0\rtEXt\0\0\0\x01\0\0\0\x01",
                b"GIF89",
                b"RIFF\0\0\0\0WEBPVP8X",
                b"RIFF\0\0\0\0WAVEfmt \0\0\0\0\0\0\0\0\0\0\0\0\0\0",
                b"not a picture, but some text that is long enough",
            ] {
                assert_eq!(size_of(bytes, format), None, "{format:?} {bytes:?}");
            }
        }
    }
}
