//! The `quality` of an image, and what it means for each encoder.

use kitchen_config::expected;
use serde::{Deserialize, Deserializer, Serialize};

use super::ImageFormat;

/// From 1 to 100. More looks better and needs more bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Quality(u8);

/// The values of `-q:v` that belong to some qualities. The others are on straight lines between
/// them. The steps are coarse, because ffmpeg has only 31 of them for JPEG.
const JPEG: &[(u8, u8)] = &[(1, 31), (10, 20), (30, 11), (50, 7), (80, 3), (100, 1)];

/// The same for `-crf`. Below 4, files grow a lot and look hardly better.
const AVIF: &[(u8, u8)] = &[(1, 58), (80, 26), (100, 4)];

impl Quality {
    /// Returns `None` for a number that is not from 1 to 100.
    pub fn new(number: u8) -> Option<Self> {
        (1..=100).contains(&number).then_some(Self(number))
    }

    /// The options of ffmpeg for an encoder and its container. The same quality looks about the
    /// same in every format that loses some.
    pub fn encoder(self, target: ImageFormat) -> String {
        match target {
            ImageFormat::Jpeg => {
                let scale = self.interpolate(JPEG);
                // Otherwise ffmpeg takes 2 for 1.
                let minimum = if scale == 1 { "-qmin 1 " } else { "" };
                format!("-c:v mjpeg {minimum}-q:v {scale} -update 1 -f image2")
            }
            ImageFormat::Png => {
                "-c:v png -pred mixed -compression_level 4 -update 1 -f image2".to_owned()
            }
            ImageFormat::Webp => format!("-c:v libwebp -quality {} -f webp", self.0),
            ImageFormat::Avif => format!(
                "-c:v libaom-av1 -still-picture 1 -usage allintra -cpu-used 6 -crf {} -f avif",
                self.interpolate(AVIF)
            ),
        }
    }

    /// Finds the value for this quality on the lines between `points`, which start at 1 and end
    /// at 100.
    fn interpolate(self, points: &[(u8, u8)]) -> u8 {
        let right = points
            .partition_point(|&(quality, _)| quality < self.0)
            .max(1);
        let (left_quality, left_value) = points[right - 1];
        let (right_quality, right_value) = points[right];
        let part = f64::from(self.0 - left_quality) / f64::from(right_quality - left_quality);
        let change = f64::from(right_value) - f64::from(left_value);
        (f64::from(left_value) + part * change).round() as u8
    }
}

/// Looks like the original at normal size.
impl Default for Quality {
    fn default() -> Self {
        Self(80)
    }
}

impl<'de> Deserialize<'de> for Quality {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        u8::deserialize(deserializer)
            .ok()
            .and_then(Self::new)
            .ok_or_else(|| expected("a whole number from 1 to 100"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOSSY: [ImageFormat; 3] = [ImageFormat::Jpeg, ImageFormat::Webp, ImageFormat::Avif];

    /// Files must not change for those who do not choose a quality.
    #[test]
    fn the_default_keeps_its_options() {
        let encoder = |target| Quality::default().encoder(target);
        assert_eq!(
            encoder(ImageFormat::Jpeg),
            "-c:v mjpeg -q:v 3 -update 1 -f image2"
        );
        assert_eq!(
            encoder(ImageFormat::Png),
            "-c:v png -pred mixed -compression_level 4 -update 1 -f image2"
        );
        assert_eq!(
            encoder(ImageFormat::Webp),
            "-c:v libwebp -quality 80 -f webp"
        );
        assert_eq!(
            encoder(ImageFormat::Avif),
            "-c:v libaom-av1 -still-picture 1 -usage allintra -cpu-used 6 -crf 26 -f avif"
        );
    }

    #[test]
    fn a_quality_has_a_value_for_each_encoder() {
        for (quality, jpeg, avif) in [
            (1, "-q:v 31 ", "-crf 58 "),
            (30, "-q:v 11 ", "-crf 46 "),
            (50, "-q:v 7 ", "-crf 38 "),
            (90, "mjpeg -q:v 2 ", "-crf 15 "),
            (100, "mjpeg -qmin 1 -q:v 1 ", "-crf 4 "),
        ] {
            let options = LOSSY.map(|target| Quality(quality).encoder(target));
            let webp = format!("-quality {quality} ");
            for (options, expected) in options.iter().zip([jpeg, &webp, avif]) {
                assert!(options.contains(expected), "{quality}: {options}");
            }
        }
    }

    #[test]
    fn more_quality_is_never_worse() {
        for points in [JPEG, AVIF] {
            let values: Vec<_> = (1..=100)
                .map(|number| Quality(number).interpolate(points))
                .collect();
            assert!(values.is_sorted_by(|a, b| a >= b), "{values:?}");
        }
    }
}
