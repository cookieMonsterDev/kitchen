//! Sources and contents for the unit tests. Tests change the fields they are about.

use std::{ffi::OsString, path::Path, time::Duration};

use super::{
    Contents, InputFormat, Limits, PlaybackLimits, Source,
    probe::{Colors, Motion, Picture, Sound},
};

pub const LIMITS: Limits = Limits {
    timeout: Duration::ZERO,
    memory_bytes: 0,
    max_pixels: 0,
    max_file_bytes: 5 << 30,
    playback: Some(PlaybackLimits {
        max_duration: Duration::from_secs(3600),
        max_frame_rate: 60,
    }),
};

pub fn source(limits: Limits) -> Source<'static> {
    Source {
        directory: Path::new("/missing"),
        format: InputFormat::Mp4,
        limits,
    }
}

pub fn video(width: u32, height: u32, frame_rate: f64) -> Picture {
    Picture {
        filters: "[0:0]null".to_owned(),
        options: Vec::new(),
        width,
        height,
        decoded_sizes: vec![(width, height)],
        canvas_sizes: Vec::new(),
        has_alpha: false,
        colors: Colors::Srgb,
        motion: Some(Motion {
            codec: "h264".to_owned(),
            frame_rate,
            output_frame_rate: None,
        }),
    }
}

pub fn sound(codec: &str) -> Sound {
    Sound {
        track: 1,
        codec: codec.to_owned(),
    }
}

/// A video of ten seconds in 720p.
pub fn contents() -> Contents {
    Contents {
        picture: Some(video(1280, 720, 30.0)),
        sound: Some(sound("aac")),
        duration: Some(10.0),
    }
}

pub fn text(options: &[OsString]) -> String {
    let options: Vec<&str> = options.iter().map(|text| text.to_str().unwrap()).collect();
    options.join(" ")
}
