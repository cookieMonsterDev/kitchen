//! The files from `fixtures/`, which describes them, and what they show.

use image::{Rgba, RgbaImage};
use serde_json::{Value, json};

use crate::support::{unique_key, upload_request};

/// A picture shows four quarters of these colors. Sound is a sine of [`PITCH`].
#[derive(Clone, Copy)]
pub struct Fixture {
    pub name: &'static str,
    pub file: &'static [u8],
    pub content_type: &'static str,
    /// As displayed. `None` for a file with only sound.
    pub size: Option<(u32, u32)>,
    pub has_alpha: bool,
    pub has_profile: bool,
    /// `None` for a still image.
    pub seconds: Option<f64>,
    /// How many pictures a video shows. The square in the middle is black and white in turn. `None`
    /// when that does not matter.
    pub pictures: Option<usize>,
    pub video_codec: Option<&'static str>,
    pub audio_codec: Option<&'static str>,
}

/// Top left, top right, bottom left, bottom right.
const QUARTERS: [[u8; 3]; 4] = [[200, 40, 40], [40, 160, 60], [40, 70, 200], [230, 200, 40]];

/// The bottom right quarter when it is half transparent and shown on white.
const PALE_QUARTER: [u8; 3] = [242, 227, 147];

/// In hertz.
pub const PITCH: f64 = 440.0;

const IMAGE: Fixture = Fixture {
    name: "",
    file: b"",
    content_type: "",
    size: Some((320, 240)),
    has_alpha: false,
    has_profile: false,
    seconds: None,
    pictures: None,
    video_codec: None,
    audio_codec: None,
};

pub const TURNED_JPEG: Fixture = Fixture {
    name: "orientation-6-gps.jpg",
    file: include_bytes!("fixtures/orientation-6-gps.jpg"),
    content_type: "image/jpeg",
    size: Some((240, 320)),
    ..IMAGE
};

pub const TRANSPARENT_PNG: Fixture = Fixture {
    name: "transparency.png",
    file: include_bytes!("fixtures/transparency.png"),
    content_type: "image/png",
    has_alpha: true,
    ..IMAGE
};

pub const TRANSPARENT_WEBP: Fixture = Fixture {
    name: "transparency.webp",
    file: include_bytes!("fixtures/transparency.webp"),
    content_type: "image/webp",
    has_alpha: true,
    ..IMAGE
};

pub const TILED_HEIC: Fixture = Fixture {
    name: "tiles-orientation-6.heic",
    file: include_bytes!("fixtures/tiles-orientation-6.heic"),
    content_type: "image/heic",
    size: Some((900, 1300)),
    has_profile: true,
    ..IMAGE
};

pub const ANIMATION: Fixture = Fixture {
    name: "animation.gif",
    file: include_bytes!("fixtures/animation.gif"),
    content_type: "image/gif",
    size: Some((160, 120)),
    seconds: Some(2.0),
    video_codec: Some("gif"),
    ..IMAGE
};

pub const IMAGES: [Fixture; 8] = [
    TURNED_JPEG,
    Fixture {
        name: "display-p3.jpg",
        file: include_bytes!("fixtures/display-p3.jpg"),
        content_type: "image/jpeg",
        has_profile: true,
        ..IMAGE
    },
    TRANSPARENT_PNG,
    TRANSPARENT_WEBP,
    Fixture {
        name: "opaque.avif",
        file: include_bytes!("fixtures/opaque.avif"),
        content_type: "image/avif",
        ..IMAGE
    },
    Fixture {
        name: "changing-size.avif",
        file: include_bytes!("fixtures/changing-size.avif"),
        content_type: "image/avif",
        size: Some((160, 120)),
        ..IMAGE
    },
    TILED_HEIC,
    ANIMATION,
];

pub const VIDEO: Fixture = Fixture {
    name: "video.mp4",
    file: include_bytes!("fixtures/video.mp4"),
    content_type: "video/mp4",
    seconds: Some(2.5),
    video_codec: Some("h264"),
    audio_codec: Some("aac"),
    ..IMAGE
};

pub const SILENT_VIDEO: Fixture = Fixture {
    name: "silent.mp4",
    file: include_bytes!("fixtures/silent.mp4"),
    video_codec: Some("av1"),
    audio_codec: None,
    ..VIDEO
};

/// Longer than two segments of a stream.
pub const PORTRAIT_VIDEO: Fixture = Fixture {
    name: "portrait.mp4",
    file: include_bytes!("fixtures/portrait.mp4"),
    size: Some((180, 320)),
    seconds: Some(13.0),
    ..VIDEO
};

/// The picture ends long before the sound, so there is none at one tenth of the duration, nor in
/// most segments of a stream.
pub const EARLY_END: Fixture = Fixture {
    name: "early-end.mp4",
    file: include_bytes!("fixtures/early-end.mp4"),
    seconds: Some(20.0),
    ..VIDEO
};

/// All of its pictures but the last are in little more than the first second.
pub const UNEVEN: Fixture = Fixture {
    name: "uneven.mp4",
    file: include_bytes!("fixtures/uneven.mp4"),
    seconds: Some(8.0),
    pictures: Some(40),
    ..VIDEO
};

/// Has 25 pictures in a second at first, and 50 at the end.
pub const FASTER: Fixture = Fixture {
    name: "faster.mp4",
    file: include_bytes!("fixtures/faster.mp4"),
    seconds: Some(9.0),
    pictures: Some(275),
    audio_codec: None,
    ..VIDEO
};

pub const VIDEOS: [Fixture; 7] = [
    VIDEO,
    SILENT_VIDEO,
    PORTRAIT_VIDEO,
    Fixture {
        name: "rotated-hdr.mov",
        file: include_bytes!("fixtures/rotated-hdr.mov"),
        content_type: "video/quicktime",
        size: Some((240, 320)),
        video_codec: Some("hevc"),
        ..VIDEO
    },
    Fixture {
        name: "no-duration.webm",
        file: include_bytes!("fixtures/no-duration.webm"),
        content_type: "video/webm",
        video_codec: Some("vp8"),
        audio_codec: Some("opus"),
        ..VIDEO
    },
    Fixture {
        name: "anamorphic.mkv",
        file: include_bytes!("fixtures/anamorphic.mkv"),
        content_type: "video/x-matroska",
        audio_codec: Some("eac3"),
        ..VIDEO
    },
    Fixture {
        name: "tv.mkv",
        file: include_bytes!("fixtures/tv.mkv"),
        content_type: "video/x-matroska",
        ..VIDEO
    },
];

const SOUND: Fixture = Fixture {
    size: None,
    seconds: Some(2.5),
    ..IMAGE
};

pub const M4A_SOUND: Fixture = Fixture {
    name: "sound.m4a",
    file: include_bytes!("fixtures/sound.m4a"),
    content_type: "audio/mp4",
    audio_codec: Some("aac"),
    ..SOUND
};

pub const SOUNDS: [Fixture; 5] = [
    Fixture {
        name: "cover-art.mp3",
        file: include_bytes!("fixtures/cover-art.mp3"),
        content_type: "audio/mpeg",
        audio_codec: Some("mp3"),
        ..SOUND
    },
    M4A_SOUND,
    Fixture {
        name: "sound.opus",
        file: include_bytes!("fixtures/sound.opus"),
        content_type: "audio/ogg",
        audio_codec: Some("opus"),
        ..SOUND
    },
    Fixture {
        name: "sound.flac",
        file: include_bytes!("fixtures/sound.flac"),
        content_type: "audio/flac",
        audio_codec: Some("flac"),
        ..SOUND
    },
    Fixture {
        name: "sound.wav",
        file: include_bytes!("fixtures/sound.wav"),
        content_type: "audio/wav",
        audio_codec: Some("pcm_s16le"),
        ..SOUND
    },
];

impl Fixture {
    pub fn upload_request(&self) -> Value {
        self.upload_request_for(self.file)
    }

    /// A request to upload another file under the name of this one.
    pub fn upload_request_for(&self, file: &[u8]) -> Value {
        let mut request = upload_request(file);
        request["key"] = json!(unique_key(self.name));
        request["content_type"] = json!(self.content_type);
        request
    }

    /// Compares what the server found out about the file.
    #[track_caller]
    pub fn check_media(&self, media: &Value) {
        let expected = json!({
            "width": self.size.map(|(width, _)| width),
            "height": self.size.map(|(_, height)| height),
            "duration_seconds": media["duration_seconds"],
            "video_codec": self.video_codec,
            "audio_codec": self.audio_codec,
        });
        assert_eq!(*media, expected, "{}", self.name);
        self.check_duration(&media["duration_seconds"]);
    }

    /// Compares the duration of the file or of what was made from it. The frames of a codec
    /// can end a little later than the sound in them.
    #[track_caller]
    pub fn check_duration(&self, seconds: &Value) {
        let is_right = match (seconds.as_f64(), self.seconds) {
            (Some(seconds), Some(expected)) => (seconds - expected).abs() < 0.1,
            (found, expected) => found == expected,
        };
        assert!(is_right, "{} has a duration of {seconds}", self.name);
    }

    /// Compares the picture with the quarters.
    #[track_caller]
    pub fn check_pixels(&self, pixels: &RgbaImage, keeps_alpha: bool, key: &str) {
        let (width, height) = pixels.dimensions();
        let mut colors = QUARTERS.map(|[red, green, blue]| [red, green, blue, 255]);
        if self.has_alpha && keeps_alpha {
            colors[3][3] = 128;
        } else if self.has_alpha {
            let [red, green, blue] = PALE_QUARTER;
            colors[3] = [red, green, blue, 255];
        }
        for (index, expected) in colors.into_iter().enumerate() {
            let (column, row) = (index as u32 % 2, index as u32 / 2);
            let pixel = pixels.get_pixel(width * (1 + 3 * column) / 5, height * (1 + 3 * row) / 5);
            assert!(
                is_close(*pixel, expected),
                "{key}: {pixel:?}, not {expected:?}"
            );
        }
        // The hole in the middle.
        let middle = pixels.get_pixel(width / 2, height / 2);
        if self.has_alpha && keeps_alpha {
            assert_eq!(middle[3], 0, "{key}");
        } else if self.has_alpha {
            assert!(is_close(*middle, [255; 4]), "{key}: {middle:?}");
        }
    }
}

fn is_close(pixel: Rgba<u8>, expected: [u8; 4]) -> bool {
    pixel
        .0
        .iter()
        .zip(expected)
        .all(|(value, expected)| value.abs_diff(expected) <= 6)
}
