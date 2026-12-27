use std::{num::NonZeroU32, path::PathBuf, str::FromStr};

use kitchen_config::EnvReader;

use super::{non_zero, seconds};
use crate::{
    media::{InputFormat, InputKind, Limits, PlaybackLimits},
    model::JobClass,
    recipes::JobSpec,
};

/// Enough for an image with the default number of pixels.
const DEFAULT_IMAGE_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Enough for a video with the default number of pixels.
const DEFAULT_VIDEO_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// 4096x2176, the largest picture of level 5 of H.265, which devices need for 4K.
const DEFAULT_MAX_VIDEO_PIXELS: u32 = 8_912_896;

/// The largest file that Azure can store with one `PUT`. S3 allows a little more.
const MAX_OUTPUT_BYTES: u64 = 5000 * 1024 * 1024;

/// With less, ffmpeg cannot write even the smallest AVIF image.
const MIN_MEMORY_BYTES: u64 = 256 * 1024 * 1024;

/// What a node does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    All,
    /// Answers requests, checks uploads and delivers events.
    Api,
    /// Runs jobs.
    Processing,
}

impl FromStr for Role {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "all" => Ok(Self::All),
            "api" => Ok(Self::Api),
            "processing" => Ok(Self::Processing),
            _ => Err("expected all, api or processing"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProcessingSettings {
    /// For jobs that make images, or only examine a file.
    pub image: ClassSettings,
    /// For jobs that make video or sound.
    pub video: ClassSettings,
}

#[derive(Clone, Copy, Debug)]
pub struct ClassSettings {
    /// Jobs of the class that run ffmpeg at the same time.
    pub concurrency: NonZeroU32,
    pub limits: Limits,
}

impl ProcessingSettings {
    pub fn limits(&self, spec: &JobSpec, format: InputFormat) -> Limits {
        let class = match spec.class() {
            JobClass::Image => self.image.limits,
            JobClass::Video => self.video.limits,
        };
        match (spec, format.kind()) {
            // A probe decodes no more than an image job, but refuses the recordings that the jobs
            // which play them would refuse.
            (JobSpec::Probe {}, InputKind::Video | InputKind::Audio) => Limits {
                max_pixels: self.video.limits.max_pixels,
                playback: self.video.limits.playback,
                ..class
            },
            _ => class,
        }
    }
}

pub fn settings(env: &mut EnvReader) -> ProcessingSettings {
    let max_image_pixels = env.parsed("MAX_IMAGE_PIXELS", non_zero(50_000_000)).get();
    let max_video_pixels = env.parsed("MAX_VIDEO_PIXELS", non_zero(DEFAULT_MAX_VIDEO_PIXELS));
    ProcessingSettings {
        image: ClassSettings {
            concurrency: env.parsed("IMAGE_JOBS", non_zero(2)),
            limits: Limits {
                timeout: seconds(env.parsed("IMAGE_TIMEOUT_SECONDS", non_zero(120))),
                memory_bytes: memory(env, "IMAGE_MEMORY_BYTES", DEFAULT_IMAGE_MEMORY_BYTES),
                max_pixels: max_image_pixels.into(),
                // Twice the largest image without compression, which has 4 channels of 16 bits.
                max_file_bytes: u64::from(max_image_pixels) * 2 * 8 + (1 << 20),
                playback: None,
            },
        },
        video: ClassSettings {
            concurrency: env.parsed("VIDEO_JOBS", non_zero(1)),
            limits: Limits {
                timeout: seconds(env.parsed("VIDEO_TIMEOUT_SECONDS", non_zero(2 * 60 * 60))),
                memory_bytes: memory(env, "VIDEO_MEMORY_BYTES", DEFAULT_VIDEO_MEMORY_BYTES),
                max_pixels: max_video_pixels.get().into(),
                max_file_bytes: MAX_OUTPUT_BYTES,
                playback: Some(PlaybackLimits {
                    max_duration: seconds(env.parsed("MAX_VIDEO_SECONDS", non_zero(60 * 60))),
                    max_frame_rate: env.parsed("MAX_VIDEO_FRAME_RATE", non_zero(60)).get(),
                }),
            },
        },
    }
}

fn memory(env: &mut EnvReader, name: &str, default: u64) -> u64 {
    let bytes = env.parsed(name, default);
    if bytes < MIN_MEMORY_BYTES {
        env.problem(name, format!("must be at least {MIN_MEMORY_BYTES}"));
    }
    bytes
}

pub fn temp_dir(env: &mut EnvReader) -> PathBuf {
    let path = env
        .optional("TEMP_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from);
    if path.is_relative() {
        env.problem("TEMP_DIR", "must be an absolute path");
    }
    path
}
