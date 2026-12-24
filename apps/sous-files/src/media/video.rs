//! Videos, also from an animation.

use super::{
    Contents, MediaError, OUTPUT, Product, Source, VideoFormat, encoding, probe::Picture,
    process::split,
};
use crate::model::Media;

pub async fn convert(
    source: Source<'_>,
    contents: &Contents,
    target: VideoFormat,
) -> Result<Vec<Product>, MediaError> {
    let picture = contents.picture()?;
    let size = encoding::even_size(picture.width, picture.height);
    let name = format!("file.{}", target.extension());

    let mut options = encoding::picture_options(picture, &[size], "");
    options.extend(split("-map [video0]"));
    options.extend(split(&frame_rate_option(source, picture)));
    if let Some(sound) = &contents.sound {
        let encoder = match target {
            VideoFormat::Mp4 => encoding::AAC,
            VideoFormat::Webm => encoding::OPUS,
        };
        options.extend(encoding::sound_options(
            sound,
            encoding::FILL_PAUSES,
            encoder,
        ));
    }
    options.extend(encoding::output_options(source));
    let bit_rate = max_bit_rate(source, contents, picture, size);
    options.extend(split(&video_encoder(target, bit_rate)));
    options.push(format!("{OUTPUT}/{name}").into());
    encoding::run(source, Some(picture), options).await?;

    let media = Media {
        width: Some(size.0),
        height: Some(size.1),
        duration_seconds: Some(encoding::measure(source, &name).await?),
        ..Media::default()
    };
    Ok(vec![Product {
        name,
        content_type: target.content_type(),
        media: Some(media),
    }])
}

/// Makes the frame rate constant, which fills the pauses of a screen recording. The control of
/// the bit rate needs that.
fn frame_rate_option(source: Source<'_>, picture: &Picture) -> String {
    match (picture.output_frame_rate(), source.limits.playback) {
        (Some(frame_rate), _) => format!("-r {frame_rate}"),
        (None, Some(limits)) => format!("-fpsmax {}", limits.max_frame_rate),
        (None, None) => String::new(),
    }
}

fn video_encoder(target: VideoFormat, max_bit_rate: u64) -> String {
    match target {
        VideoFormat::Mp4 => format!(
            "{} -maxrate {max_bit_rate} -bufsize {} -movflags +faststart -f mp4",
            encoding::H264,
            2 * max_bit_rate
        ),
        // `good` takes several times as long, for about the same picture.
        VideoFormat::Webm => format!(
            "-c:v libvpx-vp9 -deadline realtime -cpu-used 5 -row-mt 1 -tile-columns 2 -crf 32 \
            -b:v {max_bit_rate} -f webm"
        ),
    }
}

/// Lowers the quality of a long video rather than to fail at the end, when the file has become
/// too large.
fn max_bit_rate(
    source: Source<'_>,
    contents: &Contents,
    picture: &Picture,
    size: (u32, u32),
) -> u64 {
    let bit_rate = encoding::max_bit_rate(size, picture);
    let Some(duration) = contents.duration else {
        return bit_rate as u64;
    };
    // A tenth is left for the sound and the container.
    let bits = source.limits.max_file_bytes as f64 * 8.0 * 0.9;
    bit_rate.min(bits / duration) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{
        Limits,
        testing::{LIMITS, contents, source, video},
    };

    #[test]
    fn every_video_gets_a_constant_frame_rate() {
        let mut picture = video(1280, 720, 5.0);
        let source = source(LIMITS);
        assert_eq!(frame_rate_option(source, &picture), "-fpsmax 60");
        picture.motion.as_mut().unwrap().output_frame_rate = Some(28.5);
        assert_eq!(frame_rate_option(source, &picture), "-r 28.5");
    }

    #[test]
    fn the_bit_rate_is_limited() {
        assert_eq!(
            video_encoder(VideoFormat::Mp4, 1000),
            "-c:v libx264 -preset veryfast -crf 23 -maxrate 1000 -bufsize 2000 \
            -movflags +faststart -f mp4"
        );
        let webm = video_encoder(VideoFormat::Webm, 1000);
        assert!(webm.contains(" -crf 32 -b:v 1000 "), "{webm}");
    }

    #[test]
    fn a_long_video_gets_fewer_bits_rather_than_a_file_that_is_too_large() {
        let bit_rate = |duration, max_file_bytes| {
            let source = source(Limits {
                max_file_bytes,
                ..LIMITS
            });
            let contents = Contents {
                duration,
                ..contents()
            };
            let picture = contents.picture().unwrap();
            max_bit_rate(source, &contents, picture, (1280, 720))
        };
        let usual = bit_rate(None, 1);
        assert_eq!(bit_rate(Some(10.0), 1 << 30), usual);
        assert_eq!(bit_rate(Some(100.0), 10_000_000), 720_000);
    }
}
