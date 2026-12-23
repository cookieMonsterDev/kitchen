//! Finds out what a file holds.

use std::{
    ffi::OsString,
    fs::File,
    io::{self, BufReader},
};

use serde::Deserialize;
use tokio::task::spawn_blocking;

use super::{
    INPUT, InputFormat, Limits, MediaError, Source, color_profile,
    format::IMAGE_DEMUXER,
    header,
    process::{self, Tool},
};
use crate::model::Media;

/// Everything a conversion has to know about the picture in a file.
#[derive(Debug, PartialEq)]
pub struct Picture {
    /// The start of a filter graph, which joins the tiles and the transparency of the
    /// picture, and turns it upright.
    pub filters: String,
    /// The input options that `filters` need.
    pub options: Vec<String>,
    /// As displayed.
    pub width: u32,
    pub height: u32,
    pub has_alpha: bool,
    pub colors: Colors,
    /// The seconds an animation takes.
    pub duration: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Colors {
    /// sRGB, or not known to be anything else.
    Srgb,
    /// Described by an ICC profile.
    Profile,
    /// Named by the code points of a video standard, such as Display P3 or HDR.
    CodePoints,
}

impl Picture {
    pub fn media(&self) -> Media {
        Media {
            width: Some(self.width),
            height: Some(self.height),
            duration_seconds: self.duration,
            video_codec: self.duration.map(|_| "gif".to_owned()),
            audio_codec: None,
        }
    }
}

pub async fn examine(source: Source<'_>) -> Result<Picture, MediaError> {
    let Source {
        directory,
        format,
        limits,
    } = source;
    if !format.is_heif() {
        // Before a decoder allocates memory for a huge image.
        let path = directory.join(INPUT);
        let size = spawn_blocking(move || {
            let mut file = BufReader::new(File::open(path)?);
            header::declared_size(&mut file, format)
        });
        let size = size.await.map_err(io::Error::other)??;
        check_pixels(size.ok_or_else(|| invalid(format))?, limits)?;
    }

    let mut arguments = input_arguments(source);
    arguments.extend(["-of", "json", "-show_entries"].map(OsString::from));
    if format.is_heif() {
        arguments.push(HEIF_ENTRIES.into());
    } else {
        // Orientation and profile are known only after decoding.
        arguments.extend([FRAME_ENTRIES, "-read_intervals", "%+#1"].map(OsString::from));
    }
    let answer = process::run(Tool::Ffprobe, &arguments, source)
        .await
        .map_err(|error| damaged(error, format))?;
    let answer = serde_json::from_slice(&answer)
        .map_err(|_| MediaError::Failed("ffprobe gave an unknown answer".to_owned()))?;
    let picture = if format.is_heif() {
        heif_picture(&answer)
    } else {
        frame_picture(&answer, format)
    };
    // ffprobe does not fail for most damaged files, it only has less to say.
    let picture = picture
        .filter(|picture| picture.width > 0 && picture.height > 0)
        .ok_or_else(|| invalid(format))?;
    check_pixels((picture.width, picture.height), limits)?;
    Ok(picture)
}

/// Tells whether a HEIF file is the reason why a job failed, by decoding only the picture.
/// ffprobe has read only its headers.
pub async fn check_heif(source: Source<'_>, picture: &Picture) -> Result<(), MediaError> {
    let mut arguments = decoding_arguments(source, picture);
    arguments.extend(
        [
            "-filter_complex",
            &picture.filters,
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ]
        .map(OsString::from),
    );
    process::run(Tool::Ffmpeg, &arguments, source)
        .await
        .map(|_| ())
        .map_err(|error| damaged(error, source.format))
}

/// How every run of ffmpeg on a picture starts.
pub fn decoding_arguments(source: Source<'_>, picture: &Picture) -> Vec<OsString> {
    let mut arguments = vec!["-nostdin".into(), "-xerror".into()];
    arguments.extend(picture.options.iter().map(OsString::from));
    arguments.extend(input_arguments(source));
    arguments
}

/// The options that select and limit an input, for ffmpeg and ffprobe.
fn input_arguments(source: Source<'_>) -> Vec<OsString> {
    let demuxer = source.format.demuxer();
    let decoders = source.format.decoders();
    let max_pixels = source.limits.max_pixels.to_string();
    let mut arguments = vec![
        "-v",
        "error",
        "-threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        demuxer,
        "-codec_whitelist",
        decoders,
        // Only for decoders: many cameras write metadata that is slightly wrong.
        "-err_detect:v",
        "explode",
        "-max_pixels",
        &max_pixels,
        "-f",
        demuxer,
    ];
    if demuxer == IMAGE_DEMUXER {
        // The name of the file is not a pattern, and does not say the format.
        arguments.extend(["-pattern_type", "none", "-c:v", decoders]);
    }
    arguments.extend(["-i", INPUT]);
    arguments.into_iter().map(OsString::from).collect()
}

fn check_pixels((width, height): (u32, u32), limits: Limits) -> Result<(), MediaError> {
    if u64::from(width) * u64::from(height) > limits.max_pixels {
        return Err(MediaError::LimitExceeded(format!(
            "the image has {width}x{height} pixels, more than the allowed {}",
            limits.max_pixels
        )));
    }
    Ok(())
}

fn invalid(format: InputFormat) -> MediaError {
    let animated = if format == InputFormat::Webp {
        " animated,"
    } else {
        ""
    };
    MediaError::InvalidFile(format!(
        "the file is damaged,{animated} or not in the {} format",
        format.name()
    ))
}

/// ffmpeg fails to read a file whose format is right only when it is damaged.
fn damaged(error: MediaError, format: InputFormat) -> MediaError {
    match error {
        MediaError::Failed(_) => invalid(format),
        error => error,
    }
}

const FRAME_ENTRIES: &str = "stream=nb_frames,duration:\
    frame=width,height,pix_fmt,color_primaries,color_transfer:\
    frame_side_data=side_data_type,displaymatrix,size";
const HEIF_ENTRIES: &str = "stream=index,nb_frames,width,height,pix_fmt,color_primaries,color_transfer:\
    stream_disposition=default:\
    stream_side_data=side_data_type,displaymatrix,crop_top,crop_bottom,crop_left,crop_right:\
    stream_group=index,type:stream_group_disposition=default:\
    stream_group_component=width,height,coded_width,coded_height,horizontal_offset,vertical_offset:\
    stream_group_side_data=side_data_type,displaymatrix:\
    stream_group_stream=index:stream_group_stream_group=index";

/// The options that only a recent ffprobe knows.
pub const NEWEST_OPTIONS: [&str; 4] = ["-c:v", "png", "-show_entries", HEIF_ENTRIES];

/// One image as the file stores it, which is the colors of the picture or its transparency.
struct Layer<'a> {
    /// What a filter graph calls it.
    label: String,
    /// The part that is displayed.
    width: u32,
    height: u32,
    left: u32,
    top: u32,
    is_cropped: bool,
    image: &'a Image,
    side_data: &'a [SideData],
    options: Vec<String>,
}

fn frame_picture(answer: &Answer, format: InputFormat) -> Option<Picture> {
    let stream = answer.streams.first()?;
    let frame = answer.frames.first()?;
    // ffmpeg turns CMYK into RGB, but leaves the fourth plane and the profile for CMYK.
    let is_cmyk = format == InputFormat::Jpeg && frame.has_alpha();

    let layer = Layer {
        label: "0:0".to_owned(),
        width: frame.width,
        height: frame.height,
        left: 0,
        top: 0,
        is_cropped: false,
        image: frame,
        side_data: &frame.side_data_list,
        options: Vec::new(),
    };
    let mut picture = picture(&layer, None);
    picture.has_alpha = frame.has_alpha() && !is_cmyk;
    if is_cmyk {
        picture.colors = Colors::Srgb;
    }
    picture.duration = stream
        .duration
        .as_deref()
        .filter(|_| stream.is_animated())
        .and_then(|seconds| seconds.parse().ok());
    Some(picture)
}

/// A HEIF file can hold more pictures, such as previews. This is the one it calls primary.
fn heif_picture(answer: &Answer) -> Option<Picture> {
    let grid = answer
        .stream_groups
        .iter()
        .find(|group| group.r#type == "Tile Grid" && group.disposition.default == 1);
    // A stream of more frames is the track of an animation or a video.
    let stream = answer
        .streams
        .iter()
        .find(|stream| stream.disposition.default == 1 && !stream.is_animated());
    let color = match grid {
        Some(grid) => answer.grid(grid.index)?,
        None => answer.stream(stream?.index)?,
    };
    let alpha = answer
        .stream_groups
        .iter()
        .filter(|group| group.r#type.starts_with("Alpha"))
        .map(|group| answer.layers(group))
        .find(|layers| layers.iter().any(|layer| layer.label == color.label))
        .and_then(|layers| layers.into_iter().find(|layer| layer.label != color.label));
    Some(picture(&color, alpha.as_ref()))
}

fn picture(color: &Layer, alpha: Option<&Layer>) -> Picture {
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
    let turn = color.side_data.iter().find_map(SideData::turn);
    if let Some(turn) = turn {
        filters += &format!(",{turn}");
    }
    let is_on_its_side = turn.is_some_and(|turn| turn.starts_with("transpose"));
    let (width, height) = if is_on_its_side {
        (color.height, color.width)
    } else {
        (color.width, color.height)
    };
    Picture {
        filters,
        options,
        width,
        height,
        has_alpha: alpha.is_some(),
        colors: color.image.colors(color.side_data),
        duration: None,
    }
}

/// What ffprobe prints. It leaves out what it does not know.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Answer {
    streams: Vec<Stream>,
    stream_groups: Vec<StreamGroup>,
    frames: Vec<Image>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Stream {
    index: usize,
    #[serde(flatten)]
    image: Image,
    disposition: Disposition,
    nb_frames: Option<String>,
    duration: Option<String>,
}

/// A decoded frame, or what the container says about a stream.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Image {
    width: u32,
    height: u32,
    pix_fmt: String,
    color_primaries: String,
    color_transfer: String,
    side_data_list: Vec<SideData>,
}

/// Images that belong together: the tiles of a picture, or a picture and its transparency.
#[derive(Default, Deserialize)]
#[serde(default)]
struct StreamGroup {
    index: usize,
    r#type: String,
    disposition: Disposition,
    components: Vec<TileGrid>,
    side_data_list: Vec<SideData>,
    streams: Vec<Member>,
    stream_groups: Vec<Member>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct TileGrid {
    width: u32,
    height: u32,
    coded_width: u32,
    coded_height: u32,
    horizontal_offset: u32,
    vertical_offset: u32,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Member {
    index: usize,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Disposition {
    default: u8,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SideData {
    side_data_type: String,
    displaymatrix: String,
    /// In bytes. Not known in a HEIF file.
    size: usize,
    crop_top: u32,
    crop_bottom: u32,
    crop_left: u32,
    crop_right: u32,
}

impl Answer {
    fn stream(&self, index: usize) -> Option<Layer<'_>> {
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
            image,
            side_data: &image.side_data_list,
            options: Vec::new(),
        })
    }

    fn grid(&self, index: usize) -> Option<Layer<'_>> {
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
            image: &tile.image,
            side_data: &group.side_data_list,
            options: vec![
                format!("-noautorotate:g:{index}"),
                format!("-apply_cropping:g:{index}"),
                "0".to_owned(),
            ],
        })
    }

    fn layers(&self, group: &StreamGroup) -> Vec<Layer<'_>> {
        let grids = group.stream_groups.iter().map(|grid| self.grid(grid.index));
        let streams = group.streams.iter().map(|stream| self.stream(stream.index));
        grids.chain(streams).flatten().collect()
    }
}

impl Layer<'_> {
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
            format!("[{label}]crop={width}:{height}:{left}:{top}:exact=1")
        } else {
            format!("[{label}]null")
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
    fn is_animated(&self) -> bool {
        self.nb_frames.as_deref().is_some_and(|count| count != "1")
    }
}

impl Image {
    fn colors(&self, side_data: &[SideData]) -> Colors {
        const SRGB_PRIMARIES: &[&str] = &["", "unknown", "bt709"];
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

    fn is_gray(&self) -> bool {
        self.pix_fmt.starts_with("gray") || self.pix_fmt.starts_with("ya")
    }

    fn has_alpha(&self) -> bool {
        // Palettes and GIF frames can have transparent colors.
        [
            "ya", "yuva", "gbrap", "rgba", "bgra", "argb", "abgr", "pal8",
        ]
        .iter()
        .any(|start| self.pix_fmt.starts_with(start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(json: &str, format: InputFormat) -> Option<Picture> {
        frame_picture(&serde_json::from_str(json).unwrap(), format)
    }

    fn heif(json: &str) -> Option<Picture> {
        heif_picture(&serde_json::from_str(json).unwrap())
    }

    #[test]
    fn turns_a_photo_as_its_exif_data_says() {
        let json = r#"{ "frames": [ { "width": 320, "height": 240, "pix_fmt": "yuvj420p",
            "side_data_list": [ { "side_data_type": "3x3 displaymatrix", "displaymatrix":
            "\n00000000: 0 65536 0\n00000001: -65536 0 0\n00000002: 0 0 1073741824\n" },
            { "side_data_type": "EXIF metadata" } ] } ], "streams": [ { } ] }"#;
        assert_eq!(
            frame(json, InputFormat::Jpeg).unwrap(),
            Picture {
                filters: "[0:0]null,transpose=clock".to_owned(),
                options: ["-noautorotate", "-apply_cropping", "codec"]
                    .map(str::to_owned)
                    .into(),
                width: 240,
                height: 320,
                has_alpha: false,
                colors: Colors::Srgb,
                duration: None,
            }
        );
    }

    #[test]
    fn only_an_animated_gif_has_a_duration() {
        let gif = |frames| {
            format!(
                r#"{{ "frames": [ {{ "width": 160, "height": 120, "pix_fmt": "bgra" }} ],
                "streams": [ {{ "duration": "2.000000", "nb_frames": "{frames}" }} ] }}"#
            )
        };
        let duration = |frames| frame(&gif(frames), InputFormat::Gif).unwrap().duration;
        assert_eq!(duration(4), Some(2.0));
        assert_eq!(duration(1), None);
    }

    #[test]
    fn recognizes_colors_and_transparency() {
        let picture = |format, pix_fmt, more| {
            let json = format!(
                r#"{{ "frames": [ {{ "width": 1, "height": 1, "pix_fmt": "{pix_fmt}" {more} }} ],
                "streams": [ {{ }} ] }}"#
            );
            let picture = frame(&json, format).unwrap();
            (picture.has_alpha, picture.colors)
        };
        let profile = r#", "side_data_list": [ { "side_data_type": "ICC profile" } ]"#;
        let huge_profile =
            r#", "side_data_list": [ { "side_data_type": "ICC profile", "size": 16000000 } ]"#;
        let code_points = |primaries: &str, transfer: &str| {
            format!(r#", "color_primaries": "{primaries}", "color_transfer": "{transfer}""#)
        };
        let display_p3 = code_points("smpte432", "iec61966-2-1");
        let hdr = code_points("bt709", "smpte2084");
        let video = code_points("bt709", "bt709");

        use Colors::{CodePoints, Profile, Srgb};
        use InputFormat::{Jpeg, Png, Webp};
        for (format, pix_fmt, more, expected) in [
            (Jpeg, "yuvj420p", profile, (false, Profile)),
            (Jpeg, "gray", profile, (false, Srgb)),
            // CMYK
            (Jpeg, "gbrap", profile, (false, Srgb)),
            (Png, "rgba", profile, (true, Profile)),
            (Png, "rgba", huge_profile, (true, Srgb)),
            (Png, "ya8", profile, (true, Srgb)),
            (Png, "pal8", "", (true, Srgb)),
            (Png, "rgb24", &display_p3, (false, CodePoints)),
            (Png, "rgb48be", &hdr, (false, CodePoints)),
            (Webp, "yuva420p", &video, (true, Srgb)),
        ] {
            assert_eq!(picture(format, pix_fmt, more), expected, "{pix_fmt} {more}");
        }
    }

    #[test]
    fn only_a_failure_of_ffmpeg_means_a_damaged_file() {
        let text = String::new;
        let of = |error| damaged(error, InputFormat::Png);
        assert!(matches!(
            of(MediaError::Failed(text())),
            MediaError::InvalidFile(_)
        ));
        assert!(matches!(
            of(MediaError::Stopped(text())),
            MediaError::Stopped(_)
        ));
    }

    #[test]
    fn a_damaged_file_has_no_picture() {
        assert_eq!(
            frame(
                r#"{ "frames": [ ], "streams": [ { } ] }"#,
                InputFormat::Jpeg
            ),
            None
        );
        assert_eq!(heif("{ }"), None);
    }

    #[test]
    fn joins_the_tiles_of_the_primary_picture() {
        let json = r#"{ "stream_groups": [ { "index": 0, "type": "Tile Grid",
            "components": [ { "coded_width": 1536, "coded_height": 1024, "horizontal_offset": 0,
            "vertical_offset": 0, "width": 1300, "height": 900, "subcomponents": [ { }, { } ] } ],
            "disposition": { "default": 1 }, "side_data_list": [
            { "side_data_type": "EXIF metadata" }, { "side_data_type": "Display Matrix",
            "displaymatrix": "\n00000000: 0 65536 0\n00000001: -65536 0 0\n00000002: 0 0 1073741824\n" },
            { "side_data_type": "ICC Profile" } ], "stream_groups": [ ],
            "streams": [ { "index": 1 }, { "index": 2 } ] } ],
            "streams": [
            { "index": 0, "width": 320, "height": 212, "pix_fmt": "yuvj420p", "nb_frames": "1" },
            { "index": 1, "width": 512, "height": 512, "pix_fmt": "yuvj420p", "nb_frames": "1",
            "disposition": { "default": 0 } },
            { "index": 2, "width": 512, "height": 512, "pix_fmt": "yuvj420p", "nb_frames": "1",
            "disposition": { "default": 0 } } ] }"#;
        let picture = heif(json).unwrap();
        assert_eq!(
            picture.filters,
            "[0:g:0]crop=1300:900:0:0:exact=1,transpose=clock"
        );
        assert_eq!(
            picture.options[3..],
            ["-noautorotate:g:0", "-apply_cropping:g:0", "0"]
        );
        assert_eq!((picture.width, picture.height), (900, 1300));
        assert_eq!(picture.colors, Colors::Profile);
    }

    #[test]
    fn adds_the_transparency_of_a_heif_picture() {
        let crop = r#"[ { "side_data_type": "Frame Cropping", "crop_top": 0, "crop_bottom": 1,
            "crop_left": 0, "crop_right": 1 } ]"#;
        let json = format!(
            r#"{{ "stream_groups": [ {{ "index": 0,
            "type": "Alpha (Split color and alpha channels)", "components": [ ],
            "disposition": {{ "default": 0 }}, "stream_groups": [ ],
            "streams": [ {{ "index": 0 }}, {{ "index": 1 }} ] }} ],
            "streams": [
            {{ "index": 0, "width": 18, "height": 34, "pix_fmt": "yuvj420p", "nb_frames": "1",
            "disposition": {{ "default": 1 }}, "side_data_list": {crop} }},
            {{ "index": 1, "width": 18, "height": 34, "pix_fmt": "gray", "nb_frames": "1",
            "disposition": {{ "default": 0 }}, "side_data_list": {crop} }} ] }}"#
        );
        let picture = heif(&json).unwrap();
        assert_eq!(
            picture.filters,
            "[0:0]crop=17:33:0:0:exact=1[color];[0:1]crop=17:33:0:0:exact=1[alpha];\
            [color][alpha]alphamerge"
        );
        assert_eq!((picture.width, picture.height), (17, 33));
        assert!(picture.has_alpha);
    }

    #[test]
    fn colors_and_transparency_can_have_tiles() {
        let grid = |index: usize, is_primary: u8| {
            format!(
                r#"{{ "index": {index}, "type": "Tile Grid", "components": [ {{
                "coded_width": 1024, "coded_height": 512, "width": 1024, "height": 512 }} ],
                "disposition": {{ "default": {is_primary} }},
                "streams": [ {{ "index": {index} }} ] }}"#
            )
        };
        let filters = |alpha: &str| {
            let json = format!(
                r#"{{ "stream_groups": [ {}, {}, {{ "index": 2,
                "type": "Alpha (Split color and alpha channels)", {alpha} }} ],
                "streams": [ {{ "index": 0 }}, {{ "index": 1 }}, {{ "index": 2 }} ] }}"#,
                grid(0, 1),
                grid(1, 0)
            );
            heif(&json).unwrap().filters
        };
        assert_eq!(
            filters(r#""stream_groups": [ { "index": 0 }, { "index": 1 } ]"#),
            "[0:g:0]null[color];[0:g:1]null[alpha];[color][alpha]alphamerge"
        );
        assert_eq!(
            filters(r#""stream_groups": [ { "index": 0 } ], "streams": [ { "index": 2 } ]"#),
            "[0:g:0]null[color];[0:2]null[alpha];[color][alpha]alphamerge"
        );
    }

    #[test]
    fn refuses_a_video_as_a_heif_picture() {
        let json = r#"{ "streams": [ { "index": 0, "width": 640, "height": 480,
            "pix_fmt": "yuv420p", "nb_frames": "30", "disposition": { "default": 1 } } ] }"#;
        assert_eq!(heif(json), None);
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

    #[test]
    fn limits_the_pixels() {
        let limits = Limits {
            timeout: std::time::Duration::from_secs(1),
            memory_bytes: 1,
            max_pixels: 100,
        };
        assert!(check_pixels((10, 10), limits).is_ok());
        let error = check_pixels((101, 1), limits).unwrap_err();
        assert!(matches!(error, MediaError::LimitExceeded(_)));
        assert_eq!(
            error.to_string(),
            "the image has 101x1 pixels, more than the allowed 100"
        );
        assert!(check_pixels((u32::MAX, u32::MAX), limits).is_err());
    }
}
