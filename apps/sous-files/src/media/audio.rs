//! Sound, also that of a video.

use std::ffi::OsString;

use super::{
    AudioFormat, Contents, MediaError, OUTPUT, Product, Source, encoding, probe::Sound,
    process::split,
};
use crate::model::Media;

pub async fn convert(
    source: Source<'_>,
    contents: &Contents,
    target: AudioFormat,
) -> Result<Vec<Product>, MediaError> {
    let sound = contents.sound()?;
    let name = format!("file.{}", target.extension());

    let mut options = sound_options(sound, target);
    options.extend(encoding::output_options(source));
    options.push(format!("{OUTPUT}/{name}").into());
    encoding::run(source, None, options).await?;

    let media = Media {
        duration_seconds: Some(encoding::measure(source, &name).await?),
        ..Media::default()
    };
    Ok(vec![Product {
        name,
        content_type: target.content_type(),
        media: Some(media),
    }])
}

fn sound_options(sound: &Sound, target: AudioFormat) -> Vec<OsString> {
    let lossy = |encoder| encoding::sound_options(sound, "", encoder);
    let lossless = |encoder| split(&format!("-map 0:{} {encoder}", sound.track));
    match target {
        AudioFormat::Mp3 => lossy("-c:a libmp3lame -q:a 2 -f mp3"),
        AudioFormat::Aac => lossy("-c:a aac -movflags +faststart -f ipod"),
        AudioFormat::Opus => lossy("-c:a libopus -f opus"),
        AudioFormat::Flac if is_lossless(&sound.codec) => lossless("-c:a flac -f flac"),
        // The decoders of lossy formats give more bits than the sound ever had.
        AudioFormat::Flac => lossless("-c:a flac -sample_fmt s16 -f flac"),
        AudioFormat::Wav => lossless("-c:a pcm_s16le -f wav"),
    }
}

fn is_lossless(codec: &str) -> bool {
    ["flac", "alac", "pcm_"]
        .iter()
        .any(|start| codec.starts_with(start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::testing::{sound, text};

    #[test]
    fn lossy_formats_get_channels_and_a_sample_rate_that_play_everywhere() {
        let usual = "-map 0:1 -filter:a \
            aformat=sample_rates=44100|48000:channel_layouts=mono|stereo";
        for (target, encoder) in [
            (AudioFormat::Mp3, "-c:a libmp3lame -q:a 2 -f mp3"),
            (AudioFormat::Aac, "-c:a aac -movflags +faststart -f ipod"),
            (AudioFormat::Opus, "-c:a libopus -f opus"),
        ] {
            assert_eq!(
                text(&sound_options(&sound("flac"), target)),
                format!("{usual} {encoder}")
            );
        }
    }

    #[test]
    fn lossless_formats_keep_only_the_bits_that_the_sound_has() {
        for (codec, target, expected) in [
            ("flac", AudioFormat::Flac, "-c:a flac -f flac"),
            ("pcm_s24le", AudioFormat::Flac, "-c:a flac -f flac"),
            (
                "mp3",
                AudioFormat::Flac,
                "-c:a flac -sample_fmt s16 -f flac",
            ),
            ("flac", AudioFormat::Wav, "-c:a pcm_s16le -f wav"),
        ] {
            assert_eq!(
                text(&sound_options(&sound(codec), target)),
                format!("-map 0:1 {expected}"),
                "{codec}"
            );
        }
    }
}
