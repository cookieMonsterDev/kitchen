//! Which jobs to run on which uploads.

use serde::{Deserialize, Serialize};

use crate::{
    content_type::ContentTypePattern,
    media::{ImageFormat, InputFormat},
    model::{NewJob, new_id},
};

/// The name that a request uses to skip processing.
pub const NO_RECIPE: &str = "none";

/// What a job does. It is stored with the job, so existing variants must stay readable. An
/// unknown field comes from a newer version, which this one must not ignore.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum JobSpec {
    /// One image for each size, which limits its longer side.
    Thumbnail {
        format: ImageFormat,
        sizes: Vec<u32>,
    },
    Convert {
        format: ImageFormat,
    },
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
        self.input_format(content_type).is_some()
    }

    fn input_format(&self, content_type: &str) -> Option<InputFormat> {
        InputFormat::of(content_type)
            .filter(|format| self.jobs.iter().all(|job| format.supports(&job.spec)))
    }

    /// The jobs for a file of this content type, in order. `None` when it is not supported.
    pub fn new_jobs(&self, content_type: &str) -> Option<Vec<NewJob>> {
        let format = self.input_format(content_type)?;
        let new_job = |job: &RecipeJob| NewJob {
            id: new_id("job"),
            name: job.name.clone(),
            class: format.class(),
            spec: job.spec.clone(),
        };
        Some(self.jobs.iter().map(new_job).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    #[test]
    fn reads_stored_specs() {
        for (stored, spec) in [
            (
                r#"{"kind":"thumbnail","format":"webp","sizes":[320,1280]}"#,
                JobSpec::Thumbnail {
                    format: ImageFormat::Webp,
                    sizes: vec![320, 1280],
                },
            ),
            (
                r#"{"kind":"convert","format":"jpeg"}"#,
                JobSpec::Convert {
                    format: ImageFormat::Jpeg,
                },
            ),
        ] {
            assert_eq!(serde_json::to_string(&spec).unwrap(), stored);
            assert_eq!(serde_json::from_str::<JobSpec>(stored).unwrap(), spec);
        }
    }

    #[test]
    fn does_not_ignore_the_options_of_a_newer_version() {
        let stored = r#"{"kind":"convert","format":"jpeg","quality":50}"#;
        assert!(serde_json::from_str::<JobSpec>(stored).is_err());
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
