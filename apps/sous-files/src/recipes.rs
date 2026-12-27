//! Which jobs to run on which uploads.

use serde::{Deserialize, Serialize};

use crate::{
    content_type::ContentTypePattern,
    media::{Fit, ImageFormat, InputFormat, OutputFormat, Quality},
    model::{JobClass, NewJob, new_id},
};

/// The name that a request uses to skip processing.
pub const NO_RECIPE: &str = "none";

/// What a job does, as the configuration says it. It is stored with the job, so existing
/// variants must stay readable. An unknown field comes from a newer version, which this one
/// must not ignore.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum JobSpec {
    /// One image for each size.
    Thumbnail {
        format: ImageFormat,
        sizes: Vec<u32>,
        // `contain` and a quality that is not configured are left out, so that older versions can
        // read the job.
        #[serde(default, skip_serializing_if = "Fit::is_default")]
        fit: Fit,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quality: Option<Quality>,
    },
    Convert {
        format: OutputFormat,
        /// Only for an image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quality: Option<Quality>,
    },
    /// Playlists and segments. Each resolution limits the shorter side.
    Hls { resolutions: Vec<u32> },
    /// Makes nothing, and only finds out what the file holds. With braces, because Serde ignores
    /// unknown fields of a variant without them.
    Probe {},
}

impl JobSpec {
    /// Only jobs that encode video or sound are in the class for them, so an image of a video does
    /// not wait for those. A new class would strand its jobs: older versions never take them.
    pub fn class(&self) -> JobClass {
        match self {
            Self::Thumbnail { .. }
            | Self::Convert {
                format: OutputFormat::Image(_),
                ..
            }
            | Self::Probe {} => JobClass::Image,
            Self::Convert {
                format: OutputFormat::Video(_) | OutputFormat::Audio(_),
                ..
            }
            | Self::Hls { .. } => JobClass::Video,
        }
    }
}

/// The configured recipes, in order.
#[derive(Clone, Debug, Default)]
pub struct Recipes(pub Vec<Recipe>);

#[derive(Clone, Debug)]
pub struct Recipe {
    pub name: String,
    /// Empty for a recipe that runs only by name.
    pub patterns: Vec<ContentTypePattern>,
    pub jobs: Vec<RecipeJob>,
}

#[derive(Clone, Debug)]
pub struct RecipeJob {
    pub name: String,
    pub spec: JobSpec,
}

impl Recipes {
    pub fn named(&self, name: &str) -> Option<&Recipe> {
        self.0.iter().find(|recipe| recipe.name == name)
    }

    /// The recipe for an upload whose request names none.
    pub fn matching(&self, content_type: &str) -> Option<&Recipe> {
        InputFormat::of(content_type)?;
        self.0.iter().find(|recipe| {
            recipe
                .patterns
                .iter()
                .any(|pattern| pattern.matches(content_type))
        })
    }
}

impl Recipe {
    /// Whether every job can read this content type.
    pub fn supports(&self, content_type: &str) -> bool {
        InputFormat::of(content_type)
            .is_some_and(|format| self.jobs.iter().all(|job| format.supports(&job.spec)))
    }

    /// The jobs for a file of this content type, in order. `None` when it is not supported.
    pub fn new_jobs(&self, content_type: &str) -> Option<Vec<NewJob>> {
        let new_job = |job: &RecipeJob| NewJob {
            id: new_id("job"),
            name: job.name.clone(),
            class: job.spec.class(),
            spec: job.spec.clone(),
        };
        self.supports(content_type)
            .then(|| self.jobs.iter().map(new_job).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        media::{AudioFormat, VideoFormat},
        testing,
    };

    #[test]
    fn reads_stored_specs() {
        for (stored, spec) in [
            (
                r#"{"kind":"thumbnail","format":"webp","sizes":[320,1280]}"#,
                JobSpec::Thumbnail {
                    format: ImageFormat::Webp,
                    sizes: vec![320, 1280],
                    fit: Fit::Contain,
                    quality: None,
                },
            ),
            (
                r#"{"kind":"thumbnail","format":"webp","sizes":[320],"fit":"cover"}"#,
                JobSpec::Thumbnail {
                    format: ImageFormat::Webp,
                    sizes: vec![320],
                    fit: Fit::Cover,
                    quality: None,
                },
            ),
            (
                r#"{"kind":"convert","format":"jpeg"}"#,
                JobSpec::Convert {
                    format: OutputFormat::Image(ImageFormat::Jpeg),
                    quality: None,
                },
            ),
            (
                r#"{"kind":"thumbnail","format":"avif","sizes":[320],"quality":50}"#,
                JobSpec::Thumbnail {
                    format: ImageFormat::Avif,
                    sizes: vec![320],
                    fit: Fit::Contain,
                    quality: Quality::new(50),
                },
            ),
            (
                r#"{"kind":"convert","format":"jpeg","quality":50}"#,
                JobSpec::Convert {
                    format: OutputFormat::Image(ImageFormat::Jpeg),
                    quality: Quality::new(50),
                },
            ),
            (
                r#"{"kind":"convert","format":"mp4"}"#,
                JobSpec::Convert {
                    format: OutputFormat::Video(VideoFormat::Mp4),
                    quality: None,
                },
            ),
            (
                r#"{"kind":"hls","resolutions":[1080,360]}"#,
                JobSpec::Hls {
                    resolutions: vec![1080, 360],
                },
            ),
            (r#"{"kind":"probe"}"#, JobSpec::Probe {}),
        ] {
            assert_eq!(serde_json::to_string(&spec).unwrap(), stored);
            assert_eq!(serde_json::from_str::<JobSpec>(stored).unwrap(), spec);
        }
    }

    #[test]
    fn only_jobs_that_make_video_or_sound_are_in_the_video_class() {
        let convert = |format| JobSpec::Convert {
            format,
            quality: None,
        };
        for (spec, class) in [
            (
                JobSpec::Thumbnail {
                    format: ImageFormat::Webp,
                    sizes: vec![320],
                    fit: Fit::Contain,
                    quality: None,
                },
                JobClass::Image,
            ),
            (
                convert(OutputFormat::Image(ImageFormat::Jpeg)),
                JobClass::Image,
            ),
            (
                convert(OutputFormat::Video(VideoFormat::Mp4)),
                JobClass::Video,
            ),
            (
                convert(OutputFormat::Audio(AudioFormat::Mp3)),
                JobClass::Video,
            ),
            (
                JobSpec::Hls {
                    resolutions: vec![720],
                },
                JobClass::Video,
            ),
            (JobSpec::Probe {}, JobClass::Image),
        ] {
            assert_eq!(spec.class(), class, "{spec:?}");
        }
    }

    #[test]
    fn does_not_ignore_the_options_of_a_newer_version() {
        for stored in [
            r#"{"kind":"thumbnail","format":"jpeg","sizes":[320],"position":"top"}"#,
            r#"{"kind":"thumbnail","format":"jpeg","sizes":[320],"fit":"fill"}"#,
            r#"{"kind":"convert","format":"jpeg","effort":5}"#,
            r#"{"kind":"convert","format":"jpeg","quality":101}"#,
            r#"{"kind":"probe","quality":50}"#,
        ] {
            assert!(serde_json::from_str::<JobSpec>(stored).is_err(), "{stored}");
        }
    }

    /// The store returns the jobs of an upload sorted by ID.
    #[test]
    fn gives_jobs_ids_in_the_order_of_the_recipe() {
        let names = ["d", "b", "c", "a"];
        let recipe = testing::recipe("photo", &[], &names);
        let jobs = recipe.new_jobs("image/png").unwrap();
        assert!(jobs.is_sorted_by(|a, b| a.id < b.id));
        assert!(jobs.iter().map(|job| job.name.as_str()).eq(names));
    }
}
