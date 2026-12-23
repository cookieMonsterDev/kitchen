//! Still images.

use std::ffi::OsString;

use super::{
    ImageFormat, MediaError, OUTPUT, Product, Source,
    color_profile::{self, AddProfile},
    probe::{self, Colors, Picture},
    process::{self, Tool},
};
use crate::model::Media;

/// An image to make.
struct Image {
    name: String,
    width: u32,
    height: u32,
}

impl Image {
    fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Makes one image for each size, which limits its longer side.
pub async fn thumbnails(
    source: Source<'_>,
    picture: &Picture,
    target: ImageFormat,
    sizes: &[u32],
) -> Result<Vec<Product>, MediaError> {
    let images = sizes
        .iter()
        .map(|&size| {
            let (width, height) = fit(picture.width, picture.height, size);
            Image {
                name: format!("{size}.{}", target.extension()),
                width,
                height,
            }
        })
        .collect();
    make(source, picture, target, images).await
}

pub async fn convert(
    source: Source<'_>,
    picture: &Picture,
    target: ImageFormat,
) -> Result<Vec<Product>, MediaError> {
    let image = Image {
        name: format!("file.{}", target.extension()),
        width: picture.width,
        height: picture.height,
    };
    make(source, picture, target, vec![image]).await
}

/// Shrinks a size until its longer side is at most `limit`.
fn fit(width: u32, height: u32, limit: u32) -> (u32, u32) {
    let longer = width.max(height);
    if longer <= limit {
        return (width, height);
    }
    let shrink = |side: u32| {
        let rounded =
            (u64::from(side) * u64::from(limit) + u64::from(longer) / 2) / u64::from(longer);
        u32::try_from(rounded).unwrap_or(limit).max(1)
    };
    (shrink(width), shrink(height))
}

async fn make(
    source: Source<'_>,
    picture: &Picture,
    target: ImageFormat,
    images: Vec<Image>,
) -> Result<Vec<Product>, MediaError> {
    let max_side = target.max_side();
    if images
        .iter()
        .any(|image| image.width.max(image.height) > max_side)
    {
        return Err(MediaError::LimitExceeded(format!(
            "the image is more than {max_side} pixels wide or high, which {} does not allow",
            target.content_type()
        )));
    }

    for batch in batches(&images, source.limits.max_pixels) {
        let mut arguments = probe::decoding_arguments(source, picture);
        arguments.extend(output_arguments(picture, target, batch));
        let result = process::run(Tool::Ffmpeg, &arguments, source).await;
        if source.format.is_heif() && matches!(result, Err(MediaError::Failed(_))) {
            probe::check_heif(source, picture).await?;
        }
        result?;
    }
    if let Some(add_profile) = profile_adder(picture, target) {
        let carrier = source.directory.join(CARRIER);
        let output = source.directory.join(OUTPUT);
        let files = images.iter().map(|image| output.join(&image.name));
        // Compressed colors need less than a byte for each pixel, and transparency about one.
        let max_bytes = 2 * source.limits.max_pixels + (1 << 20);
        color_profile::copy(carrier, files.collect(), add_profile, max_bytes).await?;
    }

    Ok(images
        .into_iter()
        .map(|image| Product {
            name: image.name,
            content_type: target.content_type(),
            media: Media {
                width: Some(image.width),
                height: Some(image.height),
                duration_seconds: None,
                video_codec: None,
                audio_codec: None,
            },
        })
        .collect())
}

/// A tiny JPEG file with the profile of the picture, next to the input.
const CARRIER: &str = "profile.jpg";

/// How to add the profile of the picture, if it has one that ffmpeg would leave out.
fn profile_adder(picture: &Picture, target: ImageFormat) -> Option<AddProfile> {
    color_profile::adder(target).filter(|_| picture.colors == Colors::Profile)
}

/// Splits images so that one start of ffmpeg encodes at most `max_pixels`, because all its
/// encoders keep their image in memory at the same time.
fn batches(images: &[Image], max_pixels: u64) -> Vec<&[Image]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut pixels = 0;
    for (index, image) in images.iter().enumerate() {
        if index > start && pixels + image.pixels() > max_pixels {
            batches.push(&images[start..index]);
            start = index;
            pixels = 0;
        }
        pixels += image.pixels();
    }
    batches.push(&images[start..]);
    batches
}

fn output_arguments(picture: &Picture, target: ImageFormat, images: &[Image]) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = vec![
        "-filter_complex_threads".into(),
        "1".into(),
        "-filter_complex".into(),
        filter_graph(picture, target, images).into(),
    ];
    let encoder = match target {
        ImageFormat::Jpeg => "-c:v mjpeg -q:v 3 -update 1 -f image2",
        ImageFormat::Png => "-c:v png -pred mixed -compression_level 4 -update 1 -f image2",
        ImageFormat::Webp => "-c:v libwebp -quality 80 -f webp",
        ImageFormat::Avif => {
            "-c:v libaom-av1 -still-picture 1 -usage allintra -cpu-used 6 -crf 26 -f avif"
        }
    };
    for (index, image) in images.iter().enumerate() {
        arguments.extend(["-map".into(), format!("[image{index}]").into()]);
        if picture.has_alpha && target == ImageFormat::Avif {
            arguments.extend(["-map".into(), format!("[alpha{index}]").into()]);
        }
        let options = format!("-map_metadata -1 -frames:v 1 -threads 1 {encoder}");
        arguments.extend(options.split(' ').map(OsString::from));
        arguments.push(format!("{OUTPUT}/{}", image.name).into());
    }
    if profile_adder(picture, target).is_some() {
        let options = "-map [carrier] -frames:v 1 -c:v mjpeg -y -update 1 -f image2";
        arguments.extend(options.split(' ').map(OsString::from));
        arguments.push(CARRIER.into());
    }
    arguments
}

/// Describes how the picture becomes the streams `image0`, `image1` and so on, and for AVIF
/// also `alpha0` and so on.
fn filter_graph(picture: &Picture, target: ImageFormat, images: &[Image]) -> String {
    const FULL_RANGE: &str = ":out_color_matrix=bt601:out_range=pc";
    const LIMITED_RANGE: &str = ":out_color_matrix=bt601:out_range=tv";

    // The picture is upright already. 31 is EXIF, which has no name here.
    let mut shared = format!(
        "{},sidedata=mode=delete:type=31,sidedata=mode=delete:type=DISPLAYMATRIX",
        picture.filters
    );
    shared += match picture.colors {
        Colors::Profile => "",
        Colors::Srgb => {
            ",sidedata=mode=delete:type=ICC_PROFILE\
            ,setparams=color_primaries=bt709:color_trc=iec61966-2-1"
        }
        Colors::CodePoints => ",scale=out_primaries=bt709:out_transfer=iec61966-2-1",
    };
    let is_scaled = images
        .iter()
        .any(|image| (image.width, image.height) != (picture.width, picture.height));
    let keeps_alpha = picture.has_alpha && target != ImageFormat::Jpeg;
    // Transparent pixels have a color too, which must not get into their neighbors.
    let is_premultiplied = keeps_alpha && is_scaled;
    if is_premultiplied {
        shared += ",format=gbrap,premultiply=inplace=1";
    } else if picture.has_alpha && !keeps_alpha {
        // Multiplying the negative with the transparency puts the picture on white.
        shared += ",format=gbrap,negate,premultiply=inplace=1,negate,format=gbrp";
    }

    let (colors, pixels) = match (target, keeps_alpha) {
        (ImageFormat::Jpeg | ImageFormat::Avif, _) => (FULL_RANGE, "yuv420p"),
        (ImageFormat::Png, false) => ("", "rgb24"),
        (ImageFormat::Png, true) => ("", "rgba"),
        (ImageFormat::Webp, false) => (LIMITED_RANGE, "yuv420p"),
        (ImageFormat::Webp, true) if is_scaled => (LIMITED_RANGE, "yuva420p"),
        // libwebp crashes when the lines of an image are in memory from bottom to top, as
        // they are after `vflip`. A copy has them in order.
        (ImageFormat::Webp, true) => (LIMITED_RANGE, "yuva420p,copy"),
    };
    let mut copies: Vec<_> = (0..images.len())
        .map(|index| format!("[copy{index}]"))
        .collect();
    if profile_adder(picture, target).is_some() {
        copies.push("[profile]".to_owned());
    }
    let mut graph = format!(
        "sws_flags=lanczos+accurate_rnd+full_chroma_int+full_chroma_inp;\
        {shared},split={}{}",
        copies.len(),
        copies.concat()
    );
    for (index, image) in images.iter().enumerate() {
        let scale = format!("scale={}:{}", image.width, image.height);
        graph += &format!(";[copy{index}]");
        if is_premultiplied {
            graph += &format!("{scale},format=gbrap,unpremultiply=inplace=1,");
        }
        if keeps_alpha && target == ImageFormat::Avif {
            graph += &format!(
                "format=rgba,split[color{index}][both{index}];\
                [both{index}]alphaextract,format=gray[alpha{index}];[color{index}]"
            );
        }
        graph += &format!("{scale}{colors},format={pixels}[image{index}]");
    }
    if profile_adder(picture, target).is_some() {
        graph += ";[profile]scale=16:16,format=yuvj420p[carrier]";
    }
    graph
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use super::*;
    use crate::media::{InputFormat, Limits};

    fn image(name: &str, width: u32, height: u32) -> Image {
        Image {
            name: name.to_owned(),
            width,
            height,
        }
    }

    fn picture(has_alpha: bool, colors: Colors) -> Picture {
        Picture {
            filters: "[0:0]null".to_owned(),
            options: Vec::new(),
            width: 400,
            height: 300,
            has_alpha,
            colors,
            duration: None,
        }
    }

    #[test]
    fn a_size_limits_the_longer_side() {
        for (size, limit, expected) in [
            ((4032, 3024), 1280, (1280, 960)),
            ((3024, 4032), 1280, (960, 1280)),
            ((800, 600), 1280, (800, 600)),
            ((65, 65), 64, (64, 64)),
            ((1000, 667), 100, (100, 67)),
            ((1, 5000), 320, (1, 320)),
            ((u32::MAX, u32::MAX), 16, (16, 16)),
        ] {
            assert_eq!(fit(size.0, size.1, limit), expected, "{size:?} {limit}");
        }
    }

    #[test]
    fn encodes_only_so_many_pixels_at_once() {
        let images = [
            image("a", 10, 10),
            image("b", 20, 10),
            image("c", 10, 10),
            image("d", 30, 30),
        ];
        let names = |max_pixels| -> Vec<String> {
            batches(&images, max_pixels)
                .iter()
                .map(|batch| batch.iter().map(|image| image.name.as_str()).collect())
                .collect()
        };
        assert_eq!(names(2000), ["abcd"]);
        assert_eq!(names(300), ["ab", "c", "d"]);
        assert_eq!(names(1), ["a", "b", "c", "d"]);
    }

    #[tokio::test]
    async fn refuses_a_side_that_the_format_cannot_have() {
        let source = Source {
            directory: Path::new("/missing"),
            format: InputFormat::Png,
            limits: Limits {
                timeout: Duration::ZERO,
                memory_bytes: 0,
                max_pixels: u64::MAX,
            },
        };
        for (target, max_side) in [
            (ImageFormat::Jpeg, 65_500),
            (ImageFormat::Webp, 16_383),
            (ImageFormat::Avif, 65_535),
        ] {
            for (side, is_refused) in [(max_side, false), (max_side + 1, true)] {
                let picture = Picture {
                    height: side,
                    ..picture(false, Colors::Srgb)
                };
                let error = convert(source, &picture, target).await.unwrap_err();
                let is_limit = matches!(error, MediaError::LimitExceeded(_));
                assert_eq!(is_limit, is_refused, "{target:?} {side}: {error}");
            }
        }
    }

    #[test]
    fn opaque_pictures_are_only_scaled() {
        assert_eq!(
            filter_graph(
                &picture(false, Colors::Profile),
                ImageFormat::Webp,
                &[image("a", 40, 30), image("b", 400, 300)],
            ),
            "sws_flags=lanczos+accurate_rnd+full_chroma_int+full_chroma_inp;\
            [0:0]null,sidedata=mode=delete:type=31,sidedata=mode=delete:type=DISPLAYMATRIX\
            ,split=3[copy0][copy1][profile]\
            ;[copy0]scale=40:30:out_color_matrix=bt601:out_range=tv,format=yuv420p[image0]\
            ;[copy1]scale=400:300:out_color_matrix=bt601:out_range=tv,format=yuv420p[image1]\
            ;[profile]scale=16:16,format=yuvj420p[carrier]"
        );
    }

    #[test]
    fn colors_are_kept_named_or_converted() {
        let graph = |colors| {
            filter_graph(
                &picture(false, colors),
                ImageFormat::Avif,
                &[image("a", 4, 3)],
            )
        };
        assert!(!graph(Colors::Profile).contains("ICC_PROFILE"));
        assert!(graph(Colors::Srgb).contains("delete:type=ICC_PROFILE,setparams=color_primaries"));
        assert!(graph(Colors::CodePoints).contains("scale=out_primaries=bt709"));
    }

    #[test]
    fn transparency_is_kept_or_put_on_white() {
        let graph = |target, width, height| {
            filter_graph(
                &picture(true, Colors::Profile),
                target,
                &[image("a", width, height)],
            )
        };
        let white = "negate,premultiply=inplace=1,negate";
        for target in [ImageFormat::Png, ImageFormat::Webp, ImageFormat::Avif] {
            assert!(
                graph(target, 40, 30).contains(",unpremultiply"),
                "{target:?}"
            );
            assert!(
                !graph(target, 400, 300).contains("premultiply"),
                "{target:?}"
            );
        }
        assert!(graph(ImageFormat::Jpeg, 40, 30).contains(white));
        assert!(graph(ImageFormat::Jpeg, 400, 300).contains(white));
        assert!(graph(ImageFormat::Avif, 40, 30).contains("alphaextract,format=gray[alpha0]"));
    }

    #[test]
    fn every_output_gets_its_own_encoder() {
        let arguments = output_arguments(
            &picture(true, Colors::Srgb),
            ImageFormat::Avif,
            &[image("40.avif", 40, 30), image("80.avif", 80, 60)],
        );
        let arguments: Vec<&str> = arguments
            .iter()
            .map(|text| text.to_str().unwrap())
            .collect();
        let options = "-map_metadata -1 -frames:v 1 -threads 1 -c:v libaom-av1 -still-picture 1 \
            -usage allintra -cpu-used 6 -crf 26 -f avif";
        assert_eq!(
            arguments[4..].join(" "),
            format!(
                "-map [image0] -map [alpha0] {options} output/40.avif \
                -map [image1] -map [alpha1] {options} output/80.avif"
            )
        );
    }
}
