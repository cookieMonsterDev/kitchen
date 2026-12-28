use std::{collections::BTreeSet, ops::RangeInclusive};

use kitchen_config::expected;
use serde::{Deserialize, Deserializer};

use crate::{
    content_type::ContentTypePattern,
    media::{InputFormat, OutputFormat, Quality},
    recipes::{JobSpec, NO_RECIPE, Recipe, RecipeJob, Recipes},
};

const MAX_NAME_BYTES: usize = 32;
const MAX_SIZES: usize = 10;
const MIN_SIZE: u32 = 16;
const MAX_SIZE: u32 = 8192;
const MAX_RESOLUTIONS: usize = 6;
const MIN_RESOLUTION: u32 = 144;
const MAX_RESOLUTION: u32 = 2160;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipesDocument {
    #[serde(default, rename = "recipe")]
    recipes: Vec<RecipeEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecipeEntry {
    #[serde(deserialize_with = "name")]
    name: String,
    #[serde(default, rename = "match")]
    patterns: Vec<ContentTypePattern>,
    #[serde(default, rename = "job")]
    jobs: Vec<JobEntry>,
}

#[derive(Deserialize)]
struct JobEntry {
    #[serde(deserialize_with = "name")]
    name: String,
    /// Refuses unknown fields.
    #[serde(flatten)]
    spec: JobSpec,
}

pub fn resolve(document: RecipesDocument) -> Result<Recipes, String> {
    let mut recipes = Vec::new();
    for entry in document.recipes {
        let name = entry.name.clone();
        let recipe = resolve_recipe(entry, &recipes)
            .map_err(|problem| format!("recipe {name}: {problem}"))?;
        recipes.push(recipe);
    }
    Ok(Recipes(recipes))
}

fn resolve_recipe(entry: RecipeEntry, previous: &[Recipe]) -> Result<Recipe, String> {
    if entry.name == NO_RECIPE {
        return Err("this name means no processing, so choose another".to_owned());
    }
    if previous.iter().any(|recipe| recipe.name == entry.name) {
        return Err("another recipe has the same name".to_owned());
    }
    if entry.jobs.is_empty() {
        return Err("needs at least one [[recipe.job]]".to_owned());
    }
    let mut jobs = Vec::new();
    for entry in entry.jobs {
        let name = entry.name.clone();
        let job = resolve_job(entry, &jobs).map_err(|problem| format!("job {name}: {problem}"))?;
        jobs.push(job);
    }
    check_patterns(&entry.patterns, &jobs)?;
    Ok(Recipe {
        patterns: entry.patterns,
        name: entry.name,
        jobs,
    })
}

fn resolve_job(entry: JobEntry, previous: &[RecipeJob]) -> Result<RecipeJob, String> {
    if previous.iter().any(|job| job.name == entry.name) {
        return Err("another job of the recipe has the same name".to_owned());
    }
    match &entry.spec {
        JobSpec::Thumbnail {
            format,
            sizes,
            quality,
            ..
        } => {
            check_numbers("sizes", sizes, MAX_SIZES, MIN_SIZE..=MAX_SIZE)?;
            check_quality(*quality, OutputFormat::Image(*format))?;
        }
        JobSpec::Convert { format, quality } => check_quality(*quality, *format)?,
        JobSpec::Hls { resolutions } => check_numbers(
            "resolutions",
            resolutions,
            MAX_RESOLUTIONS,
            MIN_RESOLUTION..=MAX_RESOLUTION,
        )?,
        JobSpec::Probe {} => {}
    }
    Ok(RecipeJob {
        name: entry.name,
        spec: entry.spec,
    })
}

fn check_numbers(
    field: &str,
    numbers: &[u32],
    max_count: usize,
    allowed: RangeInclusive<u32>,
) -> Result<(), String> {
    let different: BTreeSet<_> = numbers.iter().collect();
    let is_valid = (1..=max_count).contains(&numbers.len())
        && different.len() == numbers.len()
        && numbers.iter().all(|number| allowed.contains(number));
    if is_valid {
        Ok(())
    } else {
        Err(format!(
            "{field} must list 1 to {max_count} different numbers from {} to {}",
            allowed.start(),
            allowed.end()
        ))
    }
}

fn check_quality(quality: Option<Quality>, target: OutputFormat) -> Result<(), String> {
    let is_lossy_image = matches!(target, OutputFormat::Image(format) if format.is_lossy());
    if quality.is_none() || is_lossy_image {
        Ok(())
    } else {
        Err("quality works only with jpeg, webp and avif, so remove it".to_owned())
    }
}

/// Job names become folders in the bucket.
fn name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let text = String::deserialize(deserializer)?;
    let is_valid = (1..=MAX_NAME_BYTES).contains(&text.len())
        && text
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'));
    if is_valid {
        Ok(text)
    } else {
        Err(expected(&format!(
            "a name of 1 to {MAX_NAME_BYTES} characters from a-z, 0-9, - and _"
        )))
    }
}

/// Without patterns the recipe needs at least one type for which a request can name it.
fn check_patterns(patterns: &[ContentTypePattern], jobs: &[RecipeJob]) -> Result<(), String> {
    let has_input = InputFormat::ALL
        .into_iter()
        .any(|format| jobs.iter().all(|job| format.supports(&job.spec)));
    if patterns.is_empty() && !has_input {
        return Err("no content type supports all of its jobs, so split it".to_owned());
    }
    for (index, pattern) in patterns.iter().enumerate() {
        // The pattern could be a misplaced secret, so the error has its position instead.
        check_pattern(pattern, jobs)
            .map_err(|problem| format!("match at position {}: {problem}", index + 1))?;
    }
    Ok(())
}

/// A pattern stands only for the types sous-files can process, so `image/*` does not
/// include SVG. Every job must support each of them.
fn check_pattern(pattern: &ContentTypePattern, jobs: &[RecipeJob]) -> Result<(), String> {
    let mut inputs = InputFormat::ALL
        .into_iter()
        .flat_map(|format| {
            format
                .content_types()
                .iter()
                .map(move |name| (format, *name))
        })
        .filter(|(_, content_type)| pattern.matches(content_type))
        .peekable();
    if inputs.peek().is_none() {
        return Err("sous-files cannot process this content type, so remove it".to_owned());
    }
    for (format, content_type) in inputs {
        if let Some(job) = jobs.iter().find(|job| !format.supports(&job.spec)) {
            return Err(format!(
                "job {}: does not support {content_type}, so change the job or match",
                job.name
            ));
        }
    }
    Ok(())
}
