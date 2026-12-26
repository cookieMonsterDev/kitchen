//! Recognizes file formats by their first bytes, to find files that clearly are not what
//! their upload promised.

use crate::content_type::essence;

/// How much of a file [`conflicts`] looks at. The formats themselves take 16 bytes, the rest
/// leaves room for white space before markup.
pub const HEAD_BYTES: usize = 512;

enum Signature {
    /// All of these bytes at these offsets.
    Bytes(&'static [(usize, &'static [u8])]),
    /// The start of a text in any case, after a byte order mark and white space.
    Text(&'static str),
}

use Signature::{Bytes, Text};

/// Content types in this table may have `*` at one end, which stands for anything.
struct Format {
    signatures: &'static [Signature],
    /// The content types a file of this format may be promised as.
    fits: &'static [&'static str],
    /// The content types it never fits, even those that no format here lists.
    never_fits: &'static [&'static str],
}

impl Format {
    /// Whether a file of this format is certainly not of the `promised` content type, which is
    /// an [`essence`].
    fn rules_out(&self, promised: &str) -> bool {
        let is_in = |types: &[&str]| types.iter().any(|pattern| matches(pattern, promised));
        let is_known = || FORMATS.iter().any(|format| is_in(format.fits));
        !is_in(self.fits) && (is_in(self.never_fits) || is_known())
    }
}

const MEDIA: &[&str] = &["image/*", "audio/*", "video/*"];
const TEXT: &[&str] = &["text/*"];

/// A signature must be long enough to never start a file of another type, because a match
/// can get the file deleted. Unlisted formats and variants are only missed.
const FORMATS: &[Format] = &[
    // JPEG
    Format {
        signatures: &[Bytes(&[(0, b"\xff\xd8\xff")])],
        fits: &["image/jpeg", "image/jpg", "image/pjpeg"],
        never_fits: TEXT,
    },
    // PNG
    Format {
        signatures: &[Bytes(&[(0, b"\x89PNG\r\n\x1a\n")])],
        fits: &["image/png", "image/apng", "image/x-png"],
        never_fits: TEXT,
    },
    // GIF
    Format {
        signatures: &[Bytes(&[(0, b"GIF87a")]), Bytes(&[(0, b"GIF89a")])],
        fits: &["image/gif"],
        never_fits: TEXT,
    },
    // WebP
    Format {
        signatures: &[Bytes(&[(0, b"RIFF"), (8, b"WEBP")])],
        fits: &["image/webp"],
        never_fits: TEXT,
    },
    // AVIF
    Format {
        signatures: &[
            Bytes(&[(0, b"\0\0"), (4, b"ftypavif")]),
            Bytes(&[(0, b"\0\0"), (4, b"ftypavis")]),
        ],
        fits: &["image/avif", "image/heif"],
        never_fits: TEXT,
    },
    // HEIC
    Format {
        signatures: &[
            Bytes(&[(0, b"\0\0"), (4, b"ftyphei")]),
            Bytes(&[(0, b"\0\0"), (4, b"ftyphev")]),
        ],
        fits: &[
            "image/heic",
            "image/heif",
            "image/heic-sequence",
            "image/heif-sequence",
        ],
        never_fits: TEXT,
    },
    // MP4, MOV and M4A. Brands that images share with them, such as mif1, are left out.
    Format {
        signatures: &[
            Bytes(&[(0, b"\0\0"), (4, b"ftypiso")]),
            Bytes(&[(0, b"\0\0"), (4, b"ftypmp4")]),
            Bytes(&[(0, b"\0\0"), (4, b"ftypavc1")]),
            Bytes(&[(0, b"\0\0"), (4, b"ftypM4")]),
            Bytes(&[(0, b"\0\0"), (4, b"ftypqt  ")]),
            Bytes(&[(0, b"\0\0"), (4, b"ftyp3g")]),
        ],
        fits: &[
            "video/mp4",
            "video/quicktime",
            "video/x-m4v",
            "video/3gpp",
            "video/3gpp2",
            "audio/mp4",
            "audio/m4a",
            "audio/x-m4a",
            "audio/3gpp",
            "audio/3gpp2",
            "application/mp4",
        ],
        never_fits: TEXT,
    },
    // WebM and Matroska
    Format {
        signatures: &[Bytes(&[(0, b"\x1a\x45\xdf\xa3")])],
        fits: &[
            "video/webm",
            "audio/webm",
            "video/matroska",
            "audio/matroska",
            "video/x-matroska",
            "audio/x-matroska",
        ],
        never_fits: TEXT,
    },
    // ID3 tags, which precede MP3 and sometimes FLAC
    Format {
        signatures: &[
            Bytes(&[(0, b"ID3\x02")]),
            Bytes(&[(0, b"ID3\x03")]),
            Bytes(&[(0, b"ID3\x04")]),
        ],
        fits: &["audio/mpeg", "audio/mp3", "audio/flac", "audio/x-flac"],
        never_fits: TEXT,
    },
    // MP3 frames of MPEG 1, 2 and 2.5
    Format {
        signatures: &[
            Bytes(&[(0, b"\xff\xfb")]),
            Bytes(&[(0, b"\xff\xfa")]),
            Bytes(&[(0, b"\xff\xf3")]),
            Bytes(&[(0, b"\xff\xf2")]),
            Bytes(&[(0, b"\xff\xe3")]),
            Bytes(&[(0, b"\xff\xe2")]),
        ],
        fits: &["audio/mpeg", "audio/mp3"],
        never_fits: TEXT,
    },
    // Ogg, which can also hold FLAC
    Format {
        signatures: &[Bytes(&[(0, b"OggS\0")])],
        fits: &[
            "audio/ogg",
            "video/ogg",
            "application/ogg",
            "audio/opus",
            "audio/vorbis",
            "audio/flac",
            "audio/x-flac",
        ],
        never_fits: TEXT,
    },
    // FLAC
    Format {
        signatures: &[Bytes(&[(0, b"fLaC"), (5, b"\0\0\x22")])],
        fits: &["audio/flac", "audio/x-flac"],
        never_fits: TEXT,
    },
    // WAV
    Format {
        signatures: &[Bytes(&[(0, b"RIFF"), (8, b"WAVE")])],
        fits: &["audio/wav", "audio/wave", "audio/x-wav", "audio/vnd.wave"],
        never_fits: TEXT,
    },
    // PDF
    Format {
        signatures: &[Bytes(&[(0, b"%PDF-")])],
        fits: &["application/pdf", "application/x-pdf"],
        never_fits: MEDIA,
    },
    // ZIP, and the documents and apps built on it
    Format {
        signatures: &[Bytes(&[(0, b"PK\x03\x04")]), Bytes(&[(0, b"PK\x05\x06")])],
        fits: &[
            "application/zip",
            "application/x-zip-compressed",
            "*+zip",
            "application/vnd.openxmlformats-officedocument.*",
            "application/vnd.android.package-archive",
        ],
        never_fits: MEDIA,
    },
    // gzip. Markup is often stored compressed, with a Content-Encoding header.
    Format {
        signatures: &[Bytes(&[(0, b"\x1f\x8b\x08")])],
        fits: &[
            "application/gzip",
            "application/x-gzip",
            "text/html",
            "text/xml",
            "application/xml",
            "*+xml",
        ],
        never_fits: MEDIA,
    },
    // Executables: ELF, PE, and Mach-O in both byte orders and for several processors
    Format {
        signatures: &[
            Bytes(&[(0, b"\x7fELF")]),
            Bytes(&[(0, b"MZ"), (3, b"\0")]),
            Bytes(&[(0, b"\xfe\xed\xfa\xce")]),
            Bytes(&[(0, b"\xfe\xed\xfa\xcf")]),
            Bytes(&[(0, b"\xce\xfa\xed\xfe")]),
            Bytes(&[(0, b"\xcf\xfa\xed\xfe")]),
            Bytes(&[(0, b"\xca\xfe\xba\xbe")]),
        ],
        fits: &[],
        never_fits: MEDIA,
    },
    // HTML
    Format {
        signatures: &[Text("<!doctype html"), Text("<html")],
        fits: &[
            "text/html",
            "application/xhtml+xml",
            "text/xml",
            "application/xml",
        ],
        never_fits: MEDIA,
    },
    // SVG and other XML
    Format {
        signatures: &[Text("<?xml"), Text("<svg")],
        fits: &["*+xml", "text/xml", "application/xml", "text/html"],
        never_fits: &[],
    },
];

/// Whether a file that starts with `start` is certainly not of the `promised` content type.
/// Unrecognized contents never conflict.
pub fn conflicts(promised: &str, start: &[u8]) -> bool {
    let head = &start[..start.len().min(HEAD_BYTES)];
    recognize(head)
        .zip(essence(promised))
        .is_some_and(|(format, promised)| format.rules_out(&promised))
}

/// Whether there are contents that [`conflicts`] finds for this content type.
pub fn can_conflict(promised: &str) -> bool {
    essence(promised)
        .is_some_and(|promised| FORMATS.iter().any(|format| format.rules_out(&promised)))
}

fn recognize(head: &[u8]) -> Option<&'static Format> {
    let text = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    let text = text.trim_ascii_start();
    let is_present = |signature: &Signature| match signature {
        Bytes(parts) => parts.iter().all(|(offset, bytes)| {
            head.get(*offset..)
                .is_some_and(|rest| rest.starts_with(bytes))
        }),
        Text(start) => text
            .get(..start.len())
            .is_some_and(|text| text.eq_ignore_ascii_case(start.as_bytes())),
    };
    FORMATS
        .iter()
        .find(|format| format.signatures.iter().any(is_present))
}

fn matches(pattern: &str, content_type: &str) -> bool {
    if let Some(end) = pattern.strip_prefix('*') {
        content_type.ends_with(end)
    } else if let Some(start) = pattern.strip_suffix('*') {
        content_type.starts_with(start)
    } else {
        content_type == pattern
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JPEG: &[u8] = b"\xff\xd8\xff\xe0\0\x10JFIF";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    const GIF: &[u8] = b"GIF89a\x01\0\x01\0";
    const WEBP: &[u8] = b"RIFF\x24\0\0\0WEBPVP8 ";
    const AVIF: &[u8] = b"\0\0\0\x20ftypavif\0\0\0\0avifmif1";
    const HEIC: &[u8] = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";
    const HEIF: &[u8] = b"\0\0\0\x18ftypmif1\0\0\0\0mif1heic";
    const MP4: &[u8] = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2";
    const MOV: &[u8] = b"\0\0\0\x14ftypqt  \0\0\x02\0qt  ";
    const M4A: &[u8] = b"\0\0\0\x1cftypM4A \0\0\x02\0M4A ";
    const WEBM: &[u8] = b"\x1a\x45\xdf\xa3\x9f\x42\x86";
    const MP3: &[u8] = b"\xff\xfb\x90\x64\0";
    const ID3: &[u8] = b"ID3\x04\0\0\0\0\0\0";
    const OGG: &[u8] = b"OggS\0\x02\0\0";
    const FLAC: &[u8] = b"fLaC\0\0\0\x22\x10\0";
    const WAV: &[u8] = b"RIFF\x24\0\0\0WAVEfmt ";
    const PDF: &[u8] = b"%PDF-1.7\n";
    const ZIP: &[u8] = b"PK\x03\x04\x14\0\x06\0";
    const GZIP: &[u8] = b"\x1f\x8b\x08\0\0\0\0\0";
    const ELF: &[u8] = b"\x7fELF\x02\x01\x01\0";
    const PE: &[u8] = b"MZ\x90\0\x03\0\0\0";
    const MACH_O: &[u8] = b"\xcf\xfa\xed\xfe\x07\0\0\x01";
    const HTML: &[u8] = b"\xef\xbb\xbf\n <!DOCTYPE html><title>";
    const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\">";
    const XML: &[u8] = b"<?xml version=\"1.0\"?>";

    #[test]
    fn accepts_contents_of_the_promised_type() {
        let docx = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        for (promised, head) in [
            ("image/jpeg", JPEG),
            ("image/png", PNG),
            ("image/gif", GIF),
            ("image/webp", WEBP),
            ("image/avif", AVIF),
            ("image/avif", HEIF),
            ("image/heic", HEIC),
            ("image/heic", HEIF),
            ("image/heif", AVIF),
            ("video/mp4", MP4),
            ("video/mp4", MOV),
            ("video/quicktime", MP4),
            ("audio/mp4", M4A),
            ("audio/x-m4a", MP4),
            ("video/webm", WEBM),
            ("video/x-matroska", WEBM),
            ("audio/mpeg", MP3),
            ("audio/mpeg", ID3),
            ("audio/flac", ID3),
            ("audio/flac", FLAC),
            ("audio/flac", OGG),
            ("audio/ogg; codecs=opus", OGG),
            ("audio/wav", WAV),
            ("application/pdf", PDF),
            ("application/zip", ZIP),
            (docx, ZIP),
            ("application/epub+zip", ZIP),
            ("application/vnd.android.package-archive", ZIP),
            ("application/gzip", GZIP),
            ("Text/HTML; charset=utf-8", HTML),
            ("text/html", XML),
            ("image/svg+xml", SVG),
            ("image/svg+xml", XML),
            ("image/svg+xml", GZIP),
            ("application/atom+xml", XML),
        ] {
            assert!(!conflicts(promised, head), "{promised} {head:?}");
        }
    }

    #[test]
    fn finds_clear_conflicts() {
        for (promised, head) in [
            ("image/jpeg", PNG),
            ("image/png", WEBP),
            ("image/webp", WAV),
            ("image/png", XML),
            ("image/heic", MP4),
            ("image/heic", AVIF),
            ("video/mp4", HEIC),
            ("video/mp4", WEBM),
            ("audio/mpeg", OGG),
            ("audio/wav", MP3),
            ("application/pdf", HTML),
            ("application/epub+zip", PDF),
            ("text/html", ELF),
            ("image/svg+xml", HTML),
        ] {
            assert!(conflicts(promised, head), "{promised} {head:?}");
        }
    }

    #[test]
    fn media_is_never_an_executable_archive_page_or_document() {
        for promised in ["image/x-unknown", "audio/x-unknown", "video/x-unknown"] {
            for head in [ELF, PE, MACH_O, ZIP, GZIP, HTML, PDF] {
                assert!(conflicts(promised, head), "{promised} {head:?}");
            }
            for head in [JPEG, MP4, MP3, XML] {
                assert!(!conflicts(promised, head), "{promised} {head:?}");
            }
        }
    }

    #[test]
    fn text_is_never_binary_media() {
        for head in [JPEG, GIF, WEBP, HEIC, MP4, WEBM, MP3, ID3, OGG, FLAC, WAV] {
            assert!(conflicts("text/plain", head), "{head:?}");
        }
        for head in [HTML, XML, GZIP, PDF] {
            assert!(!conflicts("text/plain", head), "{head:?}");
        }
    }

    #[test]
    fn text_that_looks_like_a_signature_is_still_text() {
        for text in [
            "ID3 tags explained",
            "The ftypisom brand",
            "MZ is a signature",
            "fLaC is a signature",
            "OggS is a signature",
            "RIFF and WAVE",
        ] {
            assert!(!conflicts("text/html", text.as_bytes()), "{text}");
        }
    }

    #[test]
    fn looks_only_at_the_head() {
        let page = |spaces| [&b" ".repeat(spaces), SVG].concat();
        assert!(conflicts("image/png", &page(400)));
        assert!(!conflicts("image/png", &page(HEAD_BYTES)));
    }

    #[test]
    fn tells_which_types_can_conflict() {
        for promised in [
            "image/png",
            "Image/PNG; charset=binary",
            "image/x-unknown",
            "text/plain",
            "application/pdf",
            "application/epub+zip",
        ] {
            assert!(can_conflict(promised), "{promised}");
        }
        for promised in ["application/octet-stream", "application/json", "model/obj"] {
            assert!(!can_conflict(promised), "{promised}");
        }
    }

    #[test]
    fn unknown_types_and_contents_do_not_conflict() {
        for head in [JPEG, MP4, PDF, ZIP, ELF, HTML] {
            for promised in [
                "application/octet-stream",
                "application/x-ours",
                "model/obj",
            ] {
                assert!(!conflicts(promised, head), "{promised} {head:?}");
            }
        }
        for head in [b"".as_slice(), b"\xff", b"hello", b"\0\0\0\x18ftypnew1"] {
            assert!(!conflicts("image/png", head), "{head:?}");
        }
    }
}
