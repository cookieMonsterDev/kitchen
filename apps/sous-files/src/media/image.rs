//! Still images, also from a video.

use std::{borrow::Cow, ffi::OsString};

use super::{
    Contents, Fit, ImageFormat, InputKind, MediaError, ON_WHITE, OUTPUT, Product, Quality, Source,
    color_profile::{self, AddProfile},
    probe::{self, Colors, Picture},
    process::{self, Tool, split},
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

/// Cuts out the largest square in the center. Without `exact`, ffmpeg rounds an odd side down, and
/// the image would then be stretched.
const CENTER_SQUARE: &str = ",crop='min(iw,ih)':ow:exact=1";

/// Makes one image for each size, which limits the longer side of what it shows.
pub async fn thumbnails(
    source: Source<'_>,
    contents: &Contents,
    target: ImageFormat,
    quality: Quality,
    sizes: &[u32],
    fit: Fit,
) -> Result<Vec<Product>, MediaError> {
    let picture = match fit {
        Fit::Contain => Cow::Borrowed(contents.picture()?),
        Fit::Cover => Cow::Owned(center_square(contents.picture()?)),
    };
    let images = sizes
        .iter()
        .map(|&size| {
            let (width, height) = shrink(picture.width, picture.height, size);
            Image {
                name: format!("{size}.{}", target.extension()),
                width,
                height,
            }
        })
        .collect();
    make(source, &picture, contents.duration, target, quality, images).await
}

pub async fn convert(
    source: Source<'_>,
    contents: &Contents,
    target: ImageFormat,
    quality: Quality,
) -> Result<Vec<Product>, MediaError> {
    let picture = contents.picture()?;
    let image = Image {
        name: format!("file.{}", target.extension()),
        width: picture.width,
        height: picture.height,
    };
    let images = vec![image];
    make(source, picture, contents.duration, target, quality, images).await
}

fn center_square(picture: &Picture) -> Picture {
    let side = picture.width.min(picture.height);
    Picture {
        filters: format!("{}{CENTER_SQUARE}", picture.filters),
        width: side,
        height: side,
        ..picture.clone()
    }
}

/// Shrinks a size until its longer side is at most `limit`.
fn shrink(width: u32, height: u32, limit: u32) -> (u32, u32) {
    let longer = width.max(height);
    if longer <= limit {
        return (width, height);
    }
    let scale = |side: u32| {
        let rounded =
            (u64::from(side) * u64::from(limit) + u64::from(longer) / 2) / u64::from(longer);
        u32::try_from(rounded).unwrap_or(limit).max(1)
    };
    (scale(width), scale(height))
}

async fn make(
    source: Source<'_>,
    picture: &Picture,
    duration: Option<f64>,
    target: ImageFormat,
    quality: Quality,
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

    let is_video = source.format.kind() == InputKind::Video;
    let mut start_seconds = match duration {
        // Many videos begin with black.
        Some(duration) if is_video => duration / 10.0,
        _ => 0.0,
    };
    // While the first of several images is encoded, the filters still make the others.
    for batch in batches(&images, source.limits.max_pixels / 2) {
        let mut result = encode(source, picture, target, quality, batch, start_seconds).await;
        if start_seconds > 0.0
            && let Err(MediaError::Failed(_) | MediaError::Stopped(_)) = result
        {
            // The picture can end before the sound, be damaged there, or take too long to reach.
            start_seconds = 0.0;
            result = encode(source, picture, target, quality, batch, start_seconds).await;
        }
        if (is_video || source.format.is_heif()) && matches!(result, Err(MediaError::Failed(_))) {
            probe::check_picture(source, picture).await?;
        }
        result?;
    }
    if let Some(add_profile) = profile_adder(picture, target) {
        let carrier = source.directory.join(CARRIER);
        let output = source.directory.join(OUTPUT);
        let files = images.iter().map(|image| output.join(&image.name));
        // Even noise in the best quality needs less than 1.5 bytes for the colors of each pixel, and
        // about one for its transparency.
        let max_bytes = 3 * source.limits.max_pixels + (1 << 20);
        color_profile::copy(carrier, files.collect(), add_profile, max_bytes).await?;
    }

    Ok(images
        .into_iter()
        .map(|image| Product {
            name: image.name,
            content_type: target.content_type(),
            media: Some(Media {
                width: Some(image.width),
                height: Some(image.height),
                ..Media::default()
            }),
        })
        .collect())
}

/// Makes images of the frame at a time.
async fn encode(
    source: Source<'_>,
    picture: &Picture,
    target: ImageFormat,
    quality: Quality,
    images: &[Image],
    start_seconds: f64,
) -> Result<(), MediaError> {
    // Replaces what a failed run left.
    let mut arguments = vec!["-y".into()];
    if start_seconds > 0.0 {
        arguments.extend(["-ss".into(), format!("{start_seconds:.3}").into()]);
    }
    arguments.extend(probe::picture_arguments(source, picture));
    let max_pixels = source.limits.max_pixels;
    arguments.extend(output_arguments(
        picture, target, quality, images, max_pixels,
    ));
    process::run(Tool::Ffmpeg, &arguments, source).await?;
    Ok(())
}

/// A tiny JPEG file with the profile of the picture, next to the input.
const CARRIER: &str = "profile.jpg";

/// How to add the profile of the picture, if it has one that ffmpeg would leave out.
fn profile_adder(picture: &Picture, target: ImageFormat) -> Option<AddProfile> {
    color_profile::adder(target).filter(|_| picture.colors == Colors::Profile)
}

/// Splits images so that one start of ffmpeg encodes at most `max_pixels`, or a single image,
/// because all its encoders keep their image in memory at the same time.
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

fn output_arguments(
    picture: &Picture,
    target: ImageFormat,
    quality: Quality,
    images: &[Image],
    max_pixels: u64,
) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = vec![
        "-filter_complex_threads".into(),
        "1".into(),
        "-filter_complex".into(),
        filter_graph(picture, target, images).into(),
    ];
    let encoder = quality.encoder(target);
    let can_copy_blocks = can_copy_blocks(picture.has_alpha, images, max_pixels);
    let no_block_copy = if target == ImageFormat::Avif && !can_copy_blocks {
        "-enable-intrabc 0"
    } else {
        ""
    };
    // Otherwise ffmpeg repeats the picture for as long as a GIF file shows it.
    let timing = "-fps_mode passthrough";
    for (index, image) in images.iter().enumerate() {
        arguments.extend(["-map".into(), format!("[image{index}]").into()]);
        if picture.has_alpha && target == ImageFormat::Avif {
            arguments.extend(["-map".into(), format!("[alpha{index}]").into()]);
        }
        arguments.extend(split(&format!(
            "-map_metadata -1 {timing} -threads 1 {no_block_copy} {encoder}"
        )));
        arguments.push(format!("{OUTPUT}/{}", image.name).into());
    }
    if profile_adder(picture, target).is_some() {
        arguments.extend(split(&format!(
            "-map [carrier] {timing} -c:v mjpeg -update 1 -f image2"
        )));
        arguments.push(CARRIER.into());
    }
    arguments
}

/// Whether libaom may look for parts that repeat in an image with few colors, such as a screenshot.
/// That makes the file much smaller, but needs more memory for each pixel than everything else.
fn can_copy_blocks(has_alpha: bool, images: &[Image], max_pixels: u64) -> bool {
    let pixels: u64 = images.iter().map(Image::pixels).sum();
    // The transparency is a second picture.
    let encoded_pixels = if has_alpha { 2 * pixels } else { pixels };
    encoded_pixels <= max_pixels / 5 * 2
}

/// Describes how the picture becomes the streams `image0`, `image1` and so on, and for AVIF
/// also `alpha0` and so on.
fn filter_graph(picture: &Picture, target: ImageFormat, images: &[Image]) -> String {
    const FULL_RANGE: &str = ":out_color_matrix=bt601:out_range=pc";
    const LIMITED_RANGE: &str = ":out_color_matrix=bt601:out_range=tv";

    // The picture is upright already. 31 is EXIF, which has no name here.
    let mut shared = format!(
        "{},sidedata=mode=delete:type=31,sidedata=mode=delete:type=DISPLAYMATRIX",
        picture.first_picture_filters()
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
        shared += ON_WHITE;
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
            // `unpremultiply` leaves the planes of `gbrap`, and to pack them would need another copy.
            graph += &format!(
                "format=rgba|gbrap,split[color{index}][both{index}];\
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
    use super::*;
    use crate::media::{
        InputFormat, Limits,
        testing::{LIMITS, source, text, video},
    };

    fn image(name: &str, width: u32, height: u32) -> Image {
        Image {
            name: name.to_owned(),
            width,
            height,
        }
    }

    fn picture(has_alpha: bool, colors: Colors) -> Picture {
        Picture {
            has_alpha,
            colors,
            motion: None,
            ..video(400, 300, 0.0)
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
            assert_eq!(shrink(size.0, size.1, limit), expected, "{size:?} {limit}");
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
            format: InputFormat::Png,
            ..source(Limits {
                max_pixels: u64::MAX,
                ..LIMITS
            })
        };
        for (target, max_side) in [
            (ImageFormat::Jpeg, 65_500),
            (ImageFormat::Webp, 16_383),
            (ImageFormat::Avif, 65_535),
        ] {
            for (side, is_refused) in [(max_side, false), (max_side + 1, true)] {
                let contents = Contents {
                    picture: Some(Picture {
                        height: side,
                        ..picture(false, Colors::Srgb)
                    }),
                    sound: None,
                    duration: None,
                };
                let error = convert(source, &contents, target, Quality::default())
                    .await
                    .unwrap_err();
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
            [0:0]trim=end_frame=1,sidedata=mode=delete:type=31,sidedata=mode=delete:type=DISPLAYMATRIX\
            ,split=3[copy0][copy1][profile]\
            ;[copy0]scale=40:30:out_color_matrix=bt601:out_range=tv,format=yuv420p[image0]\
            ;[copy1]scale=400:300:out_color_matrix=bt601:out_range=tv,format=yuv420p[image1]\
            ;[profile]scale=16:16,format=yuvj420p[carrier]"
        );
    }

    #[test]
    fn a_square_is_cut_after_the_picture_is_upright() {
        let turned = Picture {
            filters: "[0:0]null,transpose=clock".to_owned(),
            ..picture(true, Colors::Srgb)
        };
        let square = center_square(&turned);
        assert_eq!((square.width, square.height), (300, 300));
        let graph = |side| filter_graph(&square, ImageFormat::Png, &[image("a", side, side)]);
        let small = graph(100);
        let start = "[0:0]trim=end_frame=1,transpose=clock,crop='min(iw,ih)':ow:exact=1,sidedata";
        assert!(small.contains(start), "{small}");
        assert!(small.contains(",unpremultiply"), "{small}");
        assert!(!graph(300).contains("premultiply"));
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
            Quality::default(),
            &[image("40.avif", 40, 30), image("80.avif", 80, 60)],
            100_000,
        );
        let options = "-map_metadata -1 -fps_mode passthrough -threads 1 -c:v libaom-av1 -still-picture 1 \
            -usage allintra -cpu-used 6 -crf 26 -f avif";
        assert_eq!(
            text(&arguments[4..]),
            format!(
                "-map [image0] -map [alpha0] {options} output/40.avif \
                -map [image1] -map [alpha1] {options} output/80.avif"
            )
        );
    }

    #[test]
    fn libaom_looks_for_repeated_parts_only_in_small_pictures() {
        let is_allowed = |has_alpha, target, images: &[Image]| {
            let picture = picture(has_alpha, Colors::Srgb);
            let arguments = output_arguments(&picture, target, Quality::default(), images, 3000);
            !text(&arguments).contains("-enable-intrabc 0")
        };
        let small = || image("a", 40, 30);
        assert!(is_allowed(false, ImageFormat::Avif, &[small()]));
        assert!(!is_allowed(false, ImageFormat::Avif, &[image("a", 40, 31)]));
        // The transparency has an encoder of its own, and so has each image of a run.
        assert!(!is_allowed(true, ImageFormat::Avif, &[small()]));
        assert!(!is_allowed(false, ImageFormat::Avif, &[small(), small()]));
        // Others do not know the option.
        assert!(is_allowed(
            false,
            ImageFormat::Webp,
            &[image("a", 400, 300)]
        ));
    }
}
