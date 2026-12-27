//! What ffprobe says about a file, and what follows from it for the picture.

use serde::{Deserialize, Deserializer};

use super::{Colors, Picture};
use crate::media::color_profile;

/// What ffprobe prints. It leaves out what it does not know.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Answer {
    pub streams: Vec<Stream>,
    pub stream_groups: Vec<StreamGroup>,
    pub frames: Vec<Image>,
    pub format: Format,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Stream {
    pub index: usize,
    #[serde(flatten)]
    pub image: Image,
    pub disposition: Disposition,
    /// Empty when ffprobe does not know the codec.
    #[serde(deserialize_with = "plain_name")]
    pub codec_name: String,
    pub codec_type: String,
    /// The lowest rate that fits the times of all frames, as ffprobe guesses it. Irregular times
    /// make it far too high.
    pub r_frame_rate: String,
    pub avg_frame_rate: String,
    pub nb_frames: Option<String>,
    pub duration: Option<String>,
}

/// Names of codecs reach messages and logs, and a hijacked ffprobe could write anything there.
fn plain_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let mut name = String::deserialize(deserializer)?;
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    if name.len() > 32 || !name.bytes().all(is_plain) {
        name.clear();
    }
    Ok(name)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Format {
    pub start_time: Option<String>,
    pub duration: Option<String>,
}

/// A decoded frame, or what the container says about a stream.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// Of one pixel, such as `4:3`.
    pub sample_aspect_ratio: String,
    pub pix_fmt: String,
    pub color_space: String,
    pub color_primaries: String,
    pub color_transfer: String,
    pub side_data_list: Vec<SideData>,
}

/// Images that belong together: the tiles of a picture, or a picture and its transparency.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct StreamGroup {
    pub index: usize,
    pub r#type: String,
    pub disposition: Disposition,
    pub components: Vec<TileGrid>,
    pub side_data_list: Vec<SideData>,
    pub streams: Vec<Member>,
    pub stream_groups: Vec<Member>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct TileGrid {
    width: u32,
    height: u32,
    coded_width: u32,
    coded_height: u32,
    horizontal_offset: u32,
    vertical_offset: u32,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Member {
    pub index: usize,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Disposition {
    pub default: u8,
    pub attached_pic: u8,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct SideData {
    side_data_type: String,
    displaymatrix: String,
    /// In bytes. Not known in a HEIF file.
    size: usize,
    crop_top: u32,
    crop_bottom: u32,
    crop_left: u32,
    crop_right: u32,
}

/// One image as the file stores it, which is the colors of the picture or its transparency.
pub struct Layer<'a> {
    /// What a filter graph calls it.
    pub label: String,
    /// The part that is displayed.
    pub width: u32,
    pub height: u32,
    pub left: u32,
    pub top: u32,
    pub is_cropped: bool,
    /// On which ffmpeg joins the tiles, if there are any.
    pub canvas: Option<(u32, u32)>,
    pub image: &'a Image,
    pub side_data: &'a [SideData],
    pub options: Vec<String>,
}

impl Answer {
    pub fn stream(&self, index: usize) -> Option<Layer<'_>> {
        let stream = self.streams.iter().find(|stream| stream.index == index)?;
        let image = &stream.image;
        let crop = image
            .side_data_list
            .iter()
            .find(|data| data.side_data_type == "Frame Cropping");
        let (left, right, top, bottom) = crop.map_or((0, 0, 0, 0), |crop| {
            (
                crop.crop_left,
                crop.crop_right,
                crop.crop_top,
                crop.crop_bottom,
            )
        });
        let width = image.width.checked_sub(left)?.checked_sub(right)?;
        let height = image.height.checked_sub(top)?.checked_sub(bottom)?;
        Some(Layer {
            label: format!("0:{index}"),
            width,
            height,
            left,
            top,
            is_cropped: (width, height) != (image.width, image.height),
            canvas: None,
            image,
            side_data: &image.side_data_list,
            options: Vec::new(),
        })
    }

    pub fn grid(&self, index: usize) -> Option<Layer<'_>> {
        let group = self
            .stream_groups
            .iter()
            .find(|group| group.index == index)?;
        let grid = group.components.first()?;
        let tile = group.streams.first()?.index;
        let tile = self.streams.iter().find(|stream| stream.index == tile)?;
        Some(Layer {
            label: format!("0:g:{index}"),
            width: grid.width,
            height: grid.height,
            left: grid.horizontal_offset,
            top: grid.vertical_offset,
            is_cropped: (grid.width, grid.height) != (grid.coded_width, grid.coded_height),
            canvas: Some((grid.coded_width, grid.coded_height)),
            image: &tile.image,
            side_data: &group.side_data_list,
            options: vec![
                format!("-noautorotate:g:{index}"),
                format!("-apply_cropping:g:{index}"),
                "0".to_owned(),
            ],
        })
    }

    pub fn layers(&self, group: &StreamGroup) -> Vec<Layer<'_>> {
        let grids = group.stream_groups.iter().map(|grid| self.grid(grid.index));
        let streams = group.streams.iter().map(|stream| self.stream(stream.index));
        grids.chain(streams).flatten().collect()
    }
}

impl Layer<'_> {
    /// Starts with `null`, for which [`Picture::first_picture_filters`] has another filter.
    ///
    /// ffmpeg would crop to even sizes, and its own way to add transparency then fails.
    fn filters(&self) -> String {
        let Self {
            label,
            width,
            height,
            left,
            top,
            ..
        } = self;
        if self.is_cropped {
            format!("[{label}]null,crop={width}:{height}:{left}:{top}:exact=1")
        } else {
            format!("[{label}]null")
        }
    }

    /// The size with square pixels. The longer side of a pixel decides, as in browsers, so that
    /// the picture loses no detail.
    fn square_size(&self) -> (u32, u32) {
        let Self { width, height, .. } = *self;
        let scale = |side: u32, factor: f64| (f64::from(side) * factor).round() as u32;
        match ratio(&self.image.sample_aspect_ratio) {
            Some(shape) if shape > 1.0 => (scale(width, shape), height),
            Some(shape) if shape > 0.0 => (width, scale(height, 1.0 / shape)),
            _ => (width, height),
        }
    }
}

impl SideData {
    /// The filter that turns a picture as its display matrix says.
    fn turn(&self) -> Option<&'static str> {
        // Each of the three lines starts with an offset and a colon.
        let numbers: Vec<i64> = self
            .displaymatrix
            .lines()
            .filter_map(|line| line.split_once(':'))
            .flat_map(|(_, numbers)| numbers.split_whitespace())
            .filter_map(|number| number.parse().ok())
            .collect();
        let &[a, b, _, c, d, ..] = numbers.as_slice() else {
            return None;
        };
        match (a.signum(), b.signum(), c.signum(), d.signum()) {
            (-1, _, _, 1) => Some("hflip"),
            (-1, _, _, -1) => Some("hflip,vflip"),
            (1, _, _, -1) => Some("vflip"),
            (0, 1, -1, _) => Some("transpose=clock"),
            (0, 1, 1, _) => Some("transpose=cclock_flip"),
            (0, -1, -1, _) => Some("transpose=clock_flip"),
            (0, -1, 1, _) => Some("transpose=cclock"),
            _ => None,
        }
    }
}

impl Stream {
    pub fn is_animated(&self) -> bool {
        self.nb_frames.as_deref().is_some_and(|count| count != "1")
    }
}

impl Image {
    fn colors(&self, side_data: &[SideData]) -> Colors {
        // Those of SD video are close, and converting them would also change the brightness.
        const SRGB_PRIMARIES: &[&str] = &["", "unknown", "bt709", "smpte170m", "bt470bg"];
        // Those of video look the same, and gamma 2.2 is what PNG files say for sRGB.
        const SRGB_TRANSFERS: &[&str] = &[
            "",
            "unknown",
            "iec61966-2-1",
            "bt709",
            "smpte170m",
            "bt470m",
        ];
        // Compressed, a huge profile fits into a tiny file, and every output would carry it.
        let is_profile = |data: &SideData| {
            data.side_data_type.eq_ignore_ascii_case("ICC profile")
                && data.size <= color_profile::MAX_BYTES
        };
        if side_data.iter().chain(&self.side_data_list).any(is_profile) {
            // The outputs are never gray, so a profile for gray does not fit them.
            if self.is_gray() {
                Colors::Srgb
            } else {
                Colors::Profile
            }
        } else if SRGB_PRIMARIES.contains(&self.color_primaries.as_str())
            && SRGB_TRANSFERS.contains(&self.color_transfer.as_str())
        {
            Colors::Srgb
        } else {
            Colors::CodePoints
        }
    }

    /// Whether a video has the color matrix of HD. The decoders for VP8 and Motion JPEG do not
    /// know when the file says so, and none knows when nothing does. Players then go by the size.
    pub fn has_hd_matrix(&self) -> bool {
        let is_hd = match self.color_space.as_str() {
            "bt709" => true,
            "" | "unknown" => self.width >= 1280 || self.height > 576,
            _ => false,
        };
        is_hd && self.pix_fmt.starts_with("yuv")
    }

    fn is_gray(&self) -> bool {
        self.pix_fmt.starts_with("gray") || self.pix_fmt.starts_with("ya")
    }

    pub fn has_alpha(&self) -> bool {
        // Palettes and GIF frames can have transparent colors.
        [
            "ya", "yuva", "gbrap", "rgba", "bgra", "argb", "abgr", "pal8",
        ]
        .iter()
        .any(|start| self.pix_fmt.starts_with(start))
    }
}

/// Describes how the layers become the picture as it is displayed.
pub fn picture(color: &Layer, alpha: Option<&Layer>) -> Picture {
    let mut filters = color.filters();
    let mut options = vec![
        "-noautorotate".into(),
        "-apply_cropping".into(),
        "codec".into(),
    ];
    options.extend_from_slice(&color.options);
    if let Some(alpha) = alpha {
        filters += &format!(
            "[color];{}[alpha];[color][alpha]alphamerge",
            alpha.filters()
        );
        options.extend_from_slice(&alpha.options);
    }
    let (width, height) = color.square_size();
    if (width, height) != (color.width, color.height) {
        filters += &format!(",scale={width}:{height},setsar=1");
    }
    let turn = color.side_data.iter().find_map(SideData::turn);
    if let Some(turn) = turn {
        filters += &format!(",{turn}");
    }
    let is_on_its_side = turn.is_some_and(|turn| turn.starts_with("transpose"));
    let (width, height) = if is_on_its_side {
        (height, width)
    } else {
        (width, height)
    };
    let layers = || [Some(color), alpha].into_iter().flatten();
    Picture {
        filters,
        options,
        width,
        height,
        decoded_sizes: layers()
            .map(|layer| (layer.image.width, layer.image.height))
            .collect(),
        canvas_sizes: layers().filter_map(|layer| layer.canvas).collect(),
        has_alpha: alpha.is_some(),
        colors: color.image.colors(color.side_data),
        motion: None,
    }
}

/// Reads a number such as `30000/1001` or `4:3`.
pub fn ratio(text: &str) -> Option<f64> {
    let (dividend, divisor) = text.split_once(['/', ':'])?;
    let (dividend, divisor): (f64, f64) = (dividend.parse().ok()?, divisor.parse().ok()?);
    (divisor != 0.0).then_some(dividend / divisor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ratios() {
        assert_eq!(ratio("50/2"), Some(25.0));
        assert_eq!(ratio("3:2"), Some(1.5));
        assert_eq!(ratio("0/0"), None);
        assert_eq!(ratio("N/A"), None);
    }

    #[test]
    fn knows_every_orientation() {
        // The order of the EXIF orientations 1 to 8.
        for (matrix, turn) in [
            ([1, 0, 0, 1], None),
            ([-1, 0, 0, 1], Some("hflip")),
            ([-1, 0, 0, -1], Some("hflip,vflip")),
            ([1, 0, 0, -1], Some("vflip")),
            ([0, 1, 1, 0], Some("transpose=cclock_flip")),
            ([0, 1, -1, 0], Some("transpose=clock")),
            ([0, -1, -1, 0], Some("transpose=clock_flip")),
            ([0, -1, 1, 0], Some("transpose=cclock")),
        ] {
            let [a, b, c, d] = matrix.map(|sign| sign * 65536);
            let data = SideData {
                displaymatrix: format!(
                    "\n00000000: {a} {b} 0\n00000001: {c} {d} 0\n00000002: 0 0 1073741824\n"
                ),
                ..SideData::default()
            };
            assert_eq!(data.turn(), turn, "{matrix:?}");
        }
        assert_eq!(SideData::default().turn(), None);
    }
}
