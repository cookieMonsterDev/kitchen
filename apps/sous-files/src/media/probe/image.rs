//! Images, for which ffprobe decodes the first frame, and those of the HEIF family.

use std::{
    fs::File,
    io::{self, BufReader},
};

use tokio::task::spawn_blocking;

use super::{
    ANY_SIZE, Colors, Contents, Motion, Picture,
    answer::{Answer, Layer, picture, ratio},
    ask, check_pixels, decoder_limit, invalid,
};
use crate::media::{INPUT, InputFormat, MediaError, Source, header};

const FRAME_ENTRIES: &str = "stream=codec_name,avg_frame_rate,nb_frames,duration:\
    frame=width,height,pix_fmt,color_primaries,color_transfer:\
    frame_side_data=side_data_type,displaymatrix,size";
pub const HEIF_ENTRIES: &str = "stream=index,nb_frames,width,height,pix_fmt,color_primaries,color_transfer:\
    stream_disposition=default:\
    stream_side_data=side_data_type,displaymatrix,crop_top,crop_bottom,crop_left,crop_right:\
    stream_group=index,type:stream_group_disposition=default:\
    stream_group_component=width,height,coded_width,coded_height,horizontal_offset,vertical_offset:\
    stream_group_side_data=side_data_type,displaymatrix:\
    stream_group_stream=index:stream_group_stream_group=index";

pub async fn examine(source: Source<'_>) -> Result<Contents, MediaError> {
    let format = source.format;
    let contents = if format.is_heif() {
        let answer = ask(source, ANY_SIZE, HEIF_ENTRIES, &[]).await?;
        heif_picture(&answer).map(Contents::still)
    } else {
        // Before a decoder allocates memory for a huge image.
        let path = source.directory.join(INPUT);
        let size = spawn_blocking(move || {
            let mut file = BufReader::new(File::open(path)?);
            header::declared_size(&mut file, format)
        });
        let size = size.await.map_err(io::Error::other)??;
        let size = size.ok_or_else(|| invalid(format))?;
        check_pixels(size, source)?;
        // Orientation and profile are known only after decoding.
        let max_pixels = decoder_limit(&[size], source);
        let options = ["-read_intervals", "%+#1"];
        let answer = ask(source, max_pixels, FRAME_ENTRIES, &options).await?;
        frame_contents(&answer, format)
    };
    // ffprobe does not fail for most damaged files, it only has less to say.
    contents.ok_or_else(|| invalid(format))
}

fn frame_contents(answer: &Answer, format: InputFormat) -> Option<Contents> {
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
        canvas: None,
        image: frame,
        side_data: &frame.side_data_list,
        options: Vec::new(),
    };
    let mut picture = picture(&layer, None);
    picture.has_alpha = frame.has_alpha() && !is_cmyk;
    if is_cmyk {
        picture.colors = Colors::Srgb;
    }
    if !stream.is_animated() {
        return Some(Contents::still(picture));
    }
    picture.motion = Some(Motion {
        codec: stream.codec_name.clone(),
        frame_rate: ratio(&stream.avg_frame_rate)?,
        output_frame_rate: None,
    });
    Some(Contents {
        picture: Some(picture),
        sound: None,
        duration: stream.duration.as_deref()?.parse().ok(),
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Media;

    fn frame(json: &str, format: InputFormat) -> Option<Picture> {
        frame_contents(&serde_json::from_str(json).unwrap(), format)?.picture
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
                decoded_sizes: vec![(320, 240)],
                canvas_sizes: Vec::new(),
                has_alpha: false,
                colors: Colors::Srgb,
                motion: None,
            }
        );
    }

    #[test]
    fn only_an_animated_gif_has_a_duration() {
        let media = |frames| {
            let answer = format!(
                r#"{{ "frames": [ {{ "width": 160, "height": 120, "pix_fmt": "bgra" }} ],
                "streams": [ {{ "codec_name": "gif", "avg_frame_rate": "2/1",
                "duration": "2.000000", "nb_frames": "{frames}" }} ] }}"#
            );
            let answer = serde_json::from_str(&answer).unwrap();
            frame_contents(&answer, InputFormat::Gif).unwrap().media()
        };
        let still = Media {
            width: Some(160),
            height: Some(120),
            ..Media::default()
        };
        assert_eq!(media(1), still);
        let animation = Media {
            duration_seconds: Some(2.0),
            video_codec: Some("gif".to_owned()),
            ..still
        };
        assert_eq!(media(4), animation);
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
            "[0:g:0]null,crop=1300:900:0:0:exact=1,transpose=clock"
        );
        assert_eq!(
            picture.options[3..],
            ["-noautorotate:g:0", "-apply_cropping:g:0", "0"]
        );
        assert_eq!((picture.width, picture.height), (900, 1300));
        assert_eq!(picture.decoded_sizes, [(512, 512)]);
        assert_eq!(picture.canvas_sizes, [(1536, 1024)]);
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
            "[0:0]null,crop=17:33:0:0:exact=1[color];[0:1]null,crop=17:33:0:0:exact=1[alpha];\
            [color][alpha]alphamerge"
        );
        assert_eq!((picture.width, picture.height), (17, 33));
        assert_eq!(picture.decoded_sizes, [(18, 34), (18, 34)]);
        assert_eq!(picture.canvas_sizes, []);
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
}
