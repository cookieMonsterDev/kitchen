use std::{num::NonZeroU32, path::PathBuf, str::FromStr};

use super::{env::EnvReader, non_zero, seconds};
use crate::media::Limits;

/// Enough for an image with the default number of pixels.
const DEFAULT_IMAGE_MEMORY_BYTES: u64 = 2560 * 1024 * 1024;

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
    pub image: ClassSettings,
}

#[derive(Clone, Copy, Debug)]
pub struct ClassSettings {
    /// Jobs of the class that run ffmpeg at the same time.
    pub concurrency: NonZeroU32,
    pub limits: Limits,
}

pub fn settings(env: &mut EnvReader) -> ProcessingSettings {
    ProcessingSettings {
        image: ClassSettings {
            concurrency: env.parsed("IMAGE_JOBS", non_zero(2)),
            limits: Limits {
                timeout: seconds(env.parsed("IMAGE_TIMEOUT_SECONDS", non_zero(120))),
                memory_bytes: image_memory(env),
                max_pixels: env
                    .parsed("MAX_IMAGE_PIXELS", non_zero(50_000_000))
                    .get()
                    .into(),
            },
        },
    }
}

fn image_memory(env: &mut EnvReader) -> u64 {
    let bytes = env.parsed("IMAGE_MEMORY_BYTES", DEFAULT_IMAGE_MEMORY_BYTES);
    if bytes < MIN_MEMORY_BYTES {
        env.problem(
            "IMAGE_MEMORY_BYTES",
            format!("must be at least {MIN_MEMORY_BYTES}"),
        );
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
