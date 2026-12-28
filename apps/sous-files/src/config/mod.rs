//! Process configuration, read once at startup from environment variables.

mod api_keys;
mod buckets;
mod database;
mod processing;
mod recipes;
mod retention;
mod webhook;

use std::{
    collections::BTreeMap, ffi::OsString, net::SocketAddr, num::NonZeroU32, path::PathBuf,
    time::Duration,
};

use kitchen_config::{ConfigError, EnvReader, listen_addr};
use kitchen_telemetry::TelemetryConfig;
use tracing_subscriber::EnvFilter;

use crate::recipes::Recipes;
use api_keys::ApiKeyEntry;

pub use api_keys::ApiKey;
pub use buckets::{BucketConfig, MAX_PARTS, Provider};
pub use database::DatabaseConfig;
#[cfg(test)]
pub use processing::ClassSettings;
pub use processing::{ProcessingSettings, Role};
pub use retention::Retention;
pub use webhook::WebhookConfig;

/// What the names of all variables start with.
pub const PREFIX: &str = "SOUS_FILES_";

/// The longest expiry S3 accepts for a presigned URL.
const MAX_URL_LIFETIME_SECONDS: u32 = 7 * 24 * 60 * 60;

pub struct Config {
    pub listen_addr: SocketAddr,
    pub database: DatabaseConfig,
    /// Buckets by alias.
    pub buckets: BTreeMap<String, BucketConfig>,
    pub api_keys: Vec<ApiKey>,
    /// Those that API keys use.
    pub webhooks: Vec<WebhookConfig>,
    pub uploads: UploadSettings,
    pub retention: Retention,
    pub role: Role,
    pub recipes: Recipes,
    pub processing: ProcessingSettings,
    /// For the files of jobs.
    pub temp_dir: PathBuf,
    pub max_concurrent_requests: u32,
    pub lease_duration: Duration,
    /// Set when telemetry is exported.
    pub telemetry: Option<TelemetryConfig>,
    pub log_filter: EnvFilter,
    pub shutdown_timeout: Duration,
    /// Variables with the app's prefix that no setting uses, reported once logging works.
    pub unknown_variables: Vec<String>,
}

#[derive(Clone, Copy)]
pub struct UploadSettings {
    pub url_lifetime: Duration,
    /// The longest lifetime that a request can choose for a download URL.
    pub max_download_url_lifetime: Duration,
    pub grace_period: Duration,
    /// Delay of the first scheduled check. Later delays double.
    pub first_check_after: Duration,
    /// Limits the scheduled checks this node starts for each bucket.
    pub scheduled_checks_per_second: NonZeroU32,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_variables(std::env::vars_os())
    }

    fn from_variables(
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, ConfigError> {
        let mut env = EnvReader::new(PREFIX, variables);

        let listen_addr = listen_addr(&mut env);
        let database = database::read(&mut env);
        let buckets = env
            .toml("BUCKETS")
            .and_then(|entries| env.resolved("BUCKETS", buckets::resolve(entries)));
        let named_webhooks = webhook::read_named(&mut env);
        let entries: Option<BTreeMap<String, ApiKeyEntry>> = env.toml("API_KEYS");
        let needs_default_webhook = match &entries {
            Some(entries) => entries.values().any(|entry| entry.webhook.is_none()),
            None => named_webhooks.as_ref().is_some_and(BTreeMap::is_empty),
        };
        let api_keys = entries.and_then(|entries| {
            let aliases = buckets.iter().flat_map(BTreeMap::keys);
            // Without valid buckets and webhooks every reference to one would be reported too.
            buckets.as_ref()?;
            let webhooks = named_webhooks.as_ref()?;
            env.resolved("API_KEYS", api_keys::resolve(entries, aliases, webhooks))
        });
        let webhooks = webhook::read(
            &mut env,
            named_webhooks.unwrap_or_default(),
            api_keys.as_deref().unwrap_or_default(),
            needs_default_webhook,
        );
        let uploads = upload_settings(&mut env);
        let retention = retention::read(&mut env);
        let role = env.parsed("ROLE", Role::All);
        let recipes = env
            .optional_toml("RECIPES")
            .and_then(|document| env.resolved("RECIPES", recipes::resolve(document)))
            .unwrap_or_default();
        let processing = processing::settings(&mut env);
        let temp_dir = processing::temp_dir(&mut env);
        let max_concurrent_requests = env.parsed("MAX_CONCURRENT_REQUESTS", non_zero(1024)).get();
        let lease_duration = seconds(env.parsed("LEASE_SECONDS", non_zero(30)));
        let telemetry = TelemetryConfig::read(&mut env);
        let log_filter = env.parsed("LOG", EnvFilter::new("info"));
        let shutdown_timeout =
            Duration::from_secs(env.parsed("SHUTDOWN_TIMEOUT_SECONDS", 30_u32).into());

        let (problems, unknown_variables) = env.finish();
        let (Some(buckets), Some(api_keys), true) = (buckets, api_keys, problems.is_empty()) else {
            return Err(ConfigError(problems));
        };
        Ok(Self {
            listen_addr,
            database,
            buckets,
            api_keys,
            webhooks,
            uploads,
            retention,
            role,
            recipes,
            processing,
            temp_dir,
            max_concurrent_requests,
            lease_duration,
            telemetry,
            log_filter,
            shutdown_timeout,
            unknown_variables,
        })
    }
}

fn non_zero(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("the default is not zero")
}

fn seconds(value: NonZeroU32) -> Duration {
    Duration::from_secs(value.get().into())
}

fn url_lifetime(env: &mut EnvReader, name: &'static str) -> Duration {
    let lifetime = env.parsed(name, non_zero(3600));
    if lifetime.get() > MAX_URL_LIFETIME_SECONDS {
        env.problem(name, format!("must be at most {MAX_URL_LIFETIME_SECONDS}"));
    }
    seconds(lifetime)
}

fn upload_settings(env: &mut EnvReader) -> UploadSettings {
    UploadSettings {
        url_lifetime: url_lifetime(env, "UPLOAD_URL_LIFETIME_SECONDS"),
        max_download_url_lifetime: url_lifetime(env, "MAX_DOWNLOAD_URL_LIFETIME_SECONDS"),
        grace_period: Duration::from_secs(env.parsed("UPLOAD_GRACE_SECONDS", 3600_u32).into()),
        first_check_after: seconds(env.parsed("FIRST_CHECK_SECONDS", non_zero(30))),
        scheduled_checks_per_second: env.parsed("SCHEDULED_CHECKS_PER_SECOND", non_zero(50)),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        media::{Fit, ImageFormat, InputFormat, OutputFormat},
        model::DeliveryScope,
        recipes::JobSpec,
    };

    pub const BUCKETS: &str = r#"[photos]
        provider = "aws"
        bucket = "example-photos"
        region = "eu-central-1"
        access_key_id = "AKIA"
        secret_access_key = "hunter2"
    "#;
    const AZURE_BUCKET: &str = r#"[photos]
        provider = "azure"
        bucket = "example-photos"
        access_key_id = "exampleuploads"
        secret_access_key = "aHVudGVyMg=="
    "#;
    const API_KEYS: &str = r#"[web]
        secret_sha256 = "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        buckets = ["photos"]
    "#;

    /// Loads a valid configuration with `changes` applied. An empty value unsets.
    pub fn load(changes: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let mut variables = BTreeMap::from([
            ("DATABASE_PATH", "/data/sous-files.db"),
            ("BUCKETS", BUCKETS),
            ("API_KEYS", API_KEYS),
            ("WEBHOOK_URL", "https://api.example.com/webhooks"),
            ("WEBHOOK_SECRETS", "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw"),
        ]);
        variables.extend(changes.iter().copied());
        Config::from_variables(
            variables
                .into_iter()
                .map(|(name, value)| (format!("SOUS_FILES_{name}").into(), value.into())),
        )
    }

    fn problem(changes: &[(&str, &str)]) -> String {
        let message = load(changes).err().unwrap().to_string();
        assert!(!message.contains("hunter2"), "{message}");
        message
    }

    #[test]
    fn applies_defaults() {
        let config = load(&[]).unwrap();
        assert_eq!(config.listen_addr.port(), 8080);
        assert_eq!(config.shutdown_timeout, Duration::from_secs(30));
        assert_eq!(config.role, Role::All);
        assert!(config.recipes.0.is_empty());
        assert!(config.telemetry.is_none());
        assert_eq!(config.retention, Retention::default());
        let with_telemetry = load(&[("OTEL_ENABLED", "true")]).unwrap();
        assert!(with_telemetry.telemetry.is_some());
    }

    #[test]
    fn lists_all_problems_at_once_without_values() {
        let changes = [
            ("DATABASE_PATH", "hunter2.db"),
            ("MAX_CONCURRENT_REQUESTS", "0"),
            ("MAX_CONCURRENT_DELIVERIES", "0"),
            ("LOG", "sous_files=loud"),
            ("ROLE", "hunter2"),
            ("IMAGE_JOBS", "0"),
            ("IMAGE_TIMEOUT_SECONDS", "0"),
            ("IMAGE_MEMORY_BYTES", "1024"),
            ("MAX_IMAGE_PIXELS", "0"),
            ("VIDEO_JOBS", "0"),
            ("VIDEO_TIMEOUT_SECONDS", "0"),
            ("VIDEO_MEMORY_BYTES", "1024"),
            ("MAX_VIDEO_PIXELS", "0"),
            ("MAX_VIDEO_SECONDS", "0"),
            ("MAX_VIDEO_FRAME_RATE", "0"),
            ("TEMP_DIR", "hunter2"),
            ("EVENT_RETENTION_DAYS", "hunter2"),
            ("FAILED_UPLOAD_RETENTION_DAYS", "0"),
            ("COMPLETED_UPLOAD_RETENTION_DAYS", "-1"),
        ];
        let message = problem(&changes);
        for (name, _) in changes {
            assert!(
                message.contains(&format!("SOUS_FILES_{name} ")),
                "{message}"
            );
        }
    }

    #[test]
    fn limits_the_lifetime_of_urls() {
        let config = load(&[]).unwrap();
        assert_eq!(config.uploads.url_lifetime, Duration::from_hours(1));
        assert_eq!(
            config.uploads.max_download_url_lifetime,
            Duration::from_hours(1)
        );
        for name in [
            "UPLOAD_URL_LIFETIME_SECONDS",
            "MAX_DOWNLOAD_URL_LIFETIME_SECONDS",
        ] {
            assert!(load(&[(name, "604800")]).is_ok());
            let message = problem(&[(name, "604801")]);
            let expected = format!("SOUS_FILES_{name} must be at most 604800");
            assert!(message.contains(&expected), "{message}");
            problem(&[(name, "0")]);
        }
    }

    #[test]
    fn reads_each_retention_period_on_its_own() {
        let days = |days: u64| Some(Duration::from_hours(24 * days));
        for (name, expected) in [
            (
                "EVENT_RETENTION_DAYS",
                Retention {
                    events: days(7),
                    ..Retention::default()
                },
            ),
            (
                "FAILED_UPLOAD_RETENTION_DAYS",
                Retention {
                    failed_uploads: days(7),
                    ..Retention::default()
                },
            ),
            (
                "COMPLETED_UPLOAD_RETENTION_DAYS",
                Retention {
                    completed_uploads: days(7),
                    ..Retention::default()
                },
            ),
        ] {
            assert_eq!(load(&[(name, "7")]).unwrap().retention, expected);
            assert!(load(&[(name, "36500")]).is_ok());
            for refused in ["0", "6", "36501"] {
                let message = problem(&[(name, refused)]);
                let expected = format!("SOUS_FILES_{name} must be between 7 and 36500");
                assert!(message.contains(&expected), "{message}");
            }
        }
    }

    #[test]
    fn rejects_a_database_in_memory() {
        problem(&[("DATABASE_PATH", ":memory:")]);
        problem(&[("DATABASE_PATH", "file::memory:")]);
    }

    #[test]
    fn prefers_the_url_of_a_database_server() {
        let url = "postgres://sous:hunter2@db.example.com/files?sslmode=verify-full";
        let config = load(&[("DATABASE_URL", url)]).unwrap();
        assert!(
            matches!(&config.database, DatabaseConfig::Postgres(found) if found.expose() == url)
        );
        assert!(!format!("{:?}", config.database).contains("hunter2"));
        assert!(config.unknown_variables.is_empty());

        for url in [
            "mysql://sous:hunter2@db.example.com/files",
            "/data/hunter2.db",
            "postgres://sous:hunter2#@db.example.com/files",
            "postgres://sous:4711?hunter2@db.example.com/files",
            "postgres://sous@db.example.com/files?password=hunter2",
            "postgres://sous@db.example.com/files#hunter2",
        ] {
            let message = problem(&[("DATABASE_URL", url)]);
            assert!(message.contains("SOUS_FILES_DATABASE_URL "), "{message}");
        }
    }

    #[test]
    fn hides_a_secret_put_in_the_file_variable() {
        let message = problem(&[
            ("WEBHOOK_SECRETS", ""),
            ("WEBHOOK_SECRETS_FILE", "whsec_hunter2"),
        ]);
        assert!(
            message.contains("SOUS_FILES_WEBHOOK_SECRETS_FILE"),
            "{message}"
        );
    }

    #[test]
    fn fills_in_what_a_provider_implies() {
        let config = load(&[]).unwrap();
        let bucket = &config.buckets["photos"];
        let expected = "https://s3.eu-central-1.amazonaws.com/";
        assert_eq!(bucket.endpoint.as_str(), expected);
        assert_eq!(bucket.public_endpoint, bucket.endpoint);
        assert_eq!(config.api_keys[0].id, "web");
    }

    #[test]
    fn knows_a_storage_account_by_its_name_or_endpoint() {
        let config = load(&[("BUCKETS", AZURE_BUCKET)]).unwrap();
        let bucket = &config.buckets["photos"];
        let expected = "https://exampleuploads.blob.core.windows.net/";
        assert_eq!(bucket.endpoint.as_str(), expected);
        assert_eq!(bucket.region, "");

        let endpoint = "http://127.0.0.1:10000/exampleuploads";
        let more = format!("endpoint = \"{endpoint}\"\nmax_file_bytes = 4194304000000\n");
        let config = load(&[("BUCKETS", &format!("{AZURE_BUCKET}{more}"))]).unwrap();
        let bucket = &config.buckets["photos"];
        assert_eq!(bucket.endpoint.as_str(), endpoint);
        assert_eq!(bucket.public_endpoint, bucket.endpoint);
        assert_eq!(bucket.max_file_bytes, 4_194_304_000_000);

        for (buckets, endpoint, expected) in [
            // S3 servers have no path.
            (BUCKETS, endpoint, "http://host:port"),
            (
                AZURE_BUCKET,
                "http://127.0.0.1:10000/exampleuploads/",
                "http://host:port/account",
            ),
            (
                AZURE_BUCKET,
                "https://exampleuploads.blob.core.windows.net/files",
                "http://host:port/account",
            ),
        ] {
            let buckets = format!("{buckets}endpoint = \"{endpoint}\"\n");
            let message = problem(&[("BUCKETS", &buckets)]);
            assert!(message.ends_with(expected), "{message}");
        }
    }

    #[test]
    fn explains_problems_with_a_storage_account() {
        for (original, replacement, expected) in [
            (
                "bucket =",
                "region = \"westeurope\"\nbucket =",
                "region must not be set for this provider",
            ),
            (
                "\"exampleuploads\"",
                "\"example.com/\"",
                "access_key_id must be the name of the storage account",
            ),
            (
                "\"exampleuploads\"",
                "\"\"",
                "access_key_id must be the name of the storage account",
            ),
            (
                "aHVudGVyMg==",
                "hunter2",
                "secret_access_key must be the account key in base64",
            ),
            (
                "bucket =",
                "max_file_bytes = 4194304000001\nbucket =",
                "max_file_bytes must be between 1 and 4194304000000",
            ),
        ] {
            let bucket = AZURE_BUCKET.replace(original, replacement);
            let message = problem(&[("BUCKETS", &bucket)]);
            let expected = format!("bucket photos: {expected}");
            assert!(message.contains(&expected), "{message}");
            assert!(!message.contains("aHVudGVyMg"), "{message}");
        }
    }

    #[test]
    fn explains_problems_in_toml_without_quoting_it() {
        for (original, replacement, expected) in [
            ("\"aws\"", "\"r2\"", "bucket photos: endpoint is required"),
            (
                "region",
                "regoin",
                "line 4: expected one of `provider`, `bucket`, `region`",
            ),
            ("\"hunter2\"", "\"hunter2", "line 6"),
            ("\"AKIA\"", "7", "line 5"),
            (
                "region",
                "max_file_bytes = 5368709120001\nregion",
                "bucket photos: max_file_bytes must be between 1 and 5368709120000",
            ),
            (
                "region",
                "event_token_sha256 = \"hunter2\"\nregion",
                "bucket photos: event_token_sha256 must be the 64 hexadecimal digits",
            ),
        ] {
            let buckets = BUCKETS.replace(original, replacement);
            let message = problem(&[("BUCKETS", &buckets)]);
            assert!(message.contains(expected), "{message}");
        }
        let keys = API_KEYS.replace("photos", "hunter2");
        let message = problem(&[("API_KEYS", &keys)]);
        assert!(
            message.contains("key web: buckets may only contain photos"),
            "{message}"
        );
    }

    #[test]
    fn explains_a_toml_error_without_the_value() {
        for (name, toml, expected) in [
            (
                "API_KEYS",
                "[web]\n'x, expected hunter2' = 1",
                "line 2: expected one of `secret_sha256`, `buckets`",
            ),
            ("API_KEYS", "[web]", "line 1: missing field `secret_sha256`"),
            (
                "BUCKETS",
                "photos.provider = 'hunter2'",
                "line 1: expected one of `aws`, `r2`",
            ),
            (
                "BUCKETS",
                "photos.endpoint = 'hunter2'",
                "line 1: expected a URL such as https://host",
            ),
            (
                "BUCKETS",
                "photos.public_endpoint = 'x, expected hunter2'",
                "line 1: expected a URL such as https://host",
            ),
            (
                "BUCKETS",
                "photos.secret_access_key = ['hunter2']",
                "line 1: expected a non-empty string",
            ),
            (
                "BUCKETS",
                "photos.content_types = ['x, expected hunter2']",
                "line 1: expected a content type such as",
            ),
            ("RECIPES", "hunter2 = 1", "line 1: expected `recipe`"),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\nhunter2 = 1",
                "line 3: expected one of `name`, `match`, `job`",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'x, expected hunter2'",
                "line 2: expected a name of 1 to 32 characters from a-z, 0-9, - and _",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\nmatch = ['x, expected hunter2']",
                "line 3: expected a content type such as",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\n[[recipe.job]]\nname = 'x, expected hunter2'\nkind = 'hls'",
                "line 4: expected a name of 1 to 32 characters from a-z, 0-9, - and _",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\n[[recipe.job]]\nname = 'b'\nkind = 'hunter2'",
                "line 3: expected one of `thumbnail`, `convert`, `hls`, `probe`",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\n[[recipe.job]]\nname = 'b'\nkind = 'probe'\nhunter2 = 1",
                "line 3: is not valid TOML for this setting",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\n[[recipe.job]]\nname = 'b'\nkind = 'hls'\nhunter2 = 1",
                "line 3: expected `resolutions`",
            ),
        ] {
            let message = problem(&[(name, toml)]);
            let expected = format!("SOUS_FILES_{name} {expected}");
            assert!(message.contains(&expected), "{toml}: {message}");
        }
    }

    /// The example in the processing guide of sous-docs.
    fn documented_recipes() -> &'static str {
        toml_examples(include_str!(
            "../../../sous-docs/src/content/docs/sous-files/guides/processing.md"
        ))
        .next()
        .unwrap()
    }

    fn toml_examples(page: &str) -> impl Iterator<Item = &str> {
        page.split("```")
            .filter_map(|block| block.strip_prefix("toml\n"))
    }

    #[test]
    fn reads_the_documented_recipes() {
        let recipes = load(&[("RECIPES", documented_recipes())]).unwrap().recipes;
        let names: Vec<_> = recipes.0.iter().map(|recipe| &recipe.name).collect();
        assert_eq!(names, ["photo", "film", "avatar"]);

        let photo = recipes.matching("image/jpeg").unwrap();
        let jobs: Vec<_> = photo
            .jobs
            .iter()
            .map(|job| (&*job.name, &job.spec))
            .collect();
        let thumbnail = JobSpec::Thumbnail {
            format: ImageFormat::Webp,
            sizes: vec![320, 1280],
            fit: Fit::Contain,
            quality: None,
        };
        let web = JobSpec::Convert {
            format: OutputFormat::Image(ImageFormat::Avif),
            quality: None,
        };
        assert_eq!(jobs, [("thumbnail", &thumbnail), ("web", &web)]);
        let stream = JobSpec::Hls {
            resolutions: vec![1080, 720, 360],
        };
        assert_eq!(recipes.matching("video/mp4").unwrap().jobs[1].spec, stream);
        let avatar = recipes.named("avatar").unwrap();
        assert!(avatar.patterns.is_empty());
        let square = JobSpec::Thumbnail {
            format: ImageFormat::Jpeg,
            sizes: vec![128],
            fit: Fit::Cover,
            quality: None,
        };
        assert_eq!(avatar.jobs[0].spec, square);
    }

    #[test]
    fn a_probe_supports_every_type() {
        let recipe = "[[recipe]]\nname = 'inspect'\nmatch = ['image/*', 'video/*', 'audio/*']\n\
            [[recipe.job]]\nname = 'media'\nkind = 'probe'";
        let recipes = load(&[("RECIPES", recipe)]).unwrap().recipes;
        for content_type in ["image/heic", "video/mp4", "audio/flac"] {
            let recipe = recipes.matching(content_type).unwrap();
            assert_eq!(recipe.jobs[0].spec, JobSpec::Probe {});
            assert!(recipe.supports(content_type));
        }
    }

    #[test]
    fn a_probe_accepts_the_files_that_other_jobs_accept() {
        let settings = load(&[]).unwrap().processing;
        let poster = JobSpec::Thumbnail {
            format: ImageFormat::Webp,
            sizes: vec![320],
            fit: Fit::Contain,
            quality: None,
        };
        let limits = |spec: &JobSpec, format| {
            let limits = settings.limits(spec, format);
            let playback = limits.playback.map(|playback| playback.max_frame_rate);
            (limits.timeout.as_secs(), limits.max_pixels, playback)
        };
        for format in [InputFormat::Jpeg, InputFormat::Gif] {
            assert_eq!(limits(&JobSpec::Probe {}, format), (120, 50_000_000, None));
        }
        for format in [InputFormat::Mp4, InputFormat::Mp3] {
            let expected = (120, 8_912_896, Some(60));
            assert_eq!(limits(&JobSpec::Probe {}, format), expected);
        }
        let video = InputFormat::Mp4;
        assert_eq!(limits(&poster, video), (120, 50_000_000, None));
    }

    #[test]
    fn explains_problems_in_recipes() {
        for (original, replacement, expected) in [
            (
                "\"photo\"",
                "\"none\"",
                "recipe none: this name means no processing",
            ),
            ("\"photo\"", "\"avatar\"", "recipe avatar: another recipe"),
            (
                "\"image/*\"",
                "\"image/*\", \"hunter2/*\"",
                "recipe photo: match at position 2: sous-files cannot process",
            ),
            (
                "\"image/*\"",
                "\"image/*\", \"audio/*\"",
                "recipe photo: match at position 2: job thumbnail: does not support audio/mpeg",
            ),
            (
                "\"image/*\"",
                "\"image/svg+xml\"",
                "recipe photo: match at position 1: sous-files cannot process",
            ),
            (
                "\"web\"",
                "\"thumbnail\"",
                "recipe photo: job thumbnail: another job",
            ),
            (
                "\"avif\"",
                "\"mp4\"",
                "job web: does not support image/jpeg",
            ),
            ("\"avif\"", "\"hunter2\"", "expected jpeg, png"),
            (
                "[320, 1280]",
                "[320, 320]",
                "recipe photo: job thumbnail: sizes must list",
            ),
            (
                "[320, 1280]",
                "[15]",
                "recipe photo: job thumbnail: sizes must list",
            ),
            (
                "[320, 1280]",
                "[]",
                "recipe photo: job thumbnail: sizes must list",
            ),
            (
                "kind = \"convert\"\nformat = \"avif\"",
                "kind = \"hls\"\nresolutions = [4320]",
                "recipe photo: job web: resolutions must list",
            ),
            ("sizes = [320, 1280]", "", "missing field `sizes`"),
            ("\"cover\"", "\"hunter2\"", "expected `contain` or `cover`"),
            ("\"avif\"", "\"avif\"\nfit = \"cover\"", "expected `format`"),
            (
                "\"avif\"",
                "\"avif\"\nquality = 101",
                "expected a whole number from 1 to 100",
            ),
            (
                "\"avif\"",
                "\"avif\"\nquality = 'x, expected hunter2'",
                "expected a whole number from 1 to 100",
            ),
            (
                "\"avif\"",
                "\"png\"\nquality = 50",
                "recipe photo: job web: quality works only with jpeg, webp and avif",
            ),
            (
                "\"webp\"",
                "\"png\"\nquality = 50",
                "recipe photo: job thumbnail: quality works only with",
            ),
            (
                "kind = \"hls\"\nresolutions = [1080, 720, 360]",
                "kind = \"convert\"\nformat = \"mp4\"\nquality = 50",
                "recipe film: job stream: quality works only with",
            ),
            (
                "kind = \"hls\"\nresolutions = [1080, 720, 360]",
                "kind = \"convert\"\nformat = \"mp3\"\nquality = 50",
                "recipe film: job stream: quality works only with",
            ),
        ] {
            let recipes = documented_recipes().replacen(original, replacement, 1);
            let message = problem(&[("RECIPES", &recipes)]);
            assert!(message.contains(expected), "{message}");
        }
        let message = problem(&[("RECIPES", "[[recipe]]\nname = \"photo\"")]);
        assert!(
            message.contains("recipe photo: needs at least one"),
            "{message}"
        );
    }

    #[test]
    fn rejects_two_aliases_of_one_bucket() {
        let buckets = format!("{BUCKETS}\n{}", BUCKETS.replace("photos]", "images]"));
        let message = problem(&[("BUCKETS", &buckets)]);
        assert!(
            message.contains("bucket photos: images is the same bucket"),
            "{message}"
        );
    }

    #[test]
    fn rejects_a_weak_webhook_secret() {
        problem(&[("WEBHOOK_SECRETS", "hunter2")]);
        problem(&[("WEBHOOK_SECRETS", "whsec_aHVudGVyMg==")]);
    }

    pub const WEBHOOKS: &str = r#"[users]
        url = "https://hunter2.example.com/users"
        secrets = ["whsec_AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM="]
        [posts]
        url = "https://hunter2.example.com/posts"
        secrets = [
            "whsec_AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
            "whsec_AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=",
        ]
    "#;

    /// API keys with the webhooks that they name.
    pub fn api_keys(webhooks: &[(&str, Option<&str>)]) -> String {
        let table = |(id, webhook): &(&str, Option<&str>)| {
            let webhook = webhook.map(|name| format!("webhook = \"{name}\"\n"));
            // Every API key needs a secret of its own.
            let hash = format!("{:0>64}", hex::encode(id));
            format!(
                "[{id}]\nsecret_sha256 = \"{hash}\"\nbuckets = [\"photos\"]\n{}",
                webhook.unwrap_or_default()
            )
        };
        webhooks.iter().map(table).collect()
    }

    /// The names of the webhooks with the API keys whose events they get.
    fn scopes(config: &Config) -> Vec<(Option<&str>, Vec<&str>)> {
        let webhooks = config.webhooks.iter();
        webhooks
            .map(|webhook| {
                let api_keys = webhook.scope.api_keys().map(String::as_str);
                (webhook.name.as_deref(), api_keys.collect())
            })
            .collect()
    }

    #[test]
    fn sends_all_events_to_the_only_webhook() {
        let config = load(&[]).unwrap();
        assert_eq!(config.webhooks.len(), 1);
        let webhook = &config.webhooks[0];
        assert_eq!(
            (&webhook.name, &webhook.scope),
            (&None, &DeliveryScope::All)
        );
        assert_eq!(webhook.url.as_str(), "https://api.example.com/webhooks");
        assert_eq!(webhook.max_concurrent_deliveries, 128);
    }

    #[test]
    fn gives_each_webhook_the_events_of_the_api_keys_that_name_it() {
        let shared = api_keys(&[
            ("a", Some("users")),
            ("b", None),
            ("c", Some("users")),
            ("d", Some("posts")),
        ]);
        let config = load(&[("WEBHOOKS", WEBHOOKS), ("API_KEYS", &shared)]).unwrap();
        let expected = [
            (None, vec!["b"]),
            (Some("posts"), vec!["d"]),
            (Some("users"), vec!["a", "c"]),
        ];
        assert_eq!(scopes(&config), expected);
        let posts = &config.webhooks[1];
        assert_eq!(posts.url.path(), "/posts");
        let signatures = posts.keys.sign("evt_1", 1, b"{}");
        assert_eq!(signatures.split(' ').count(), 2);

        // The other one is not used, but the default one no longer gets the events of all API keys.
        let config = load(&[("WEBHOOKS", WEBHOOKS)]).unwrap();
        assert_eq!(scopes(&config), [(None, vec!["web"])]);
    }

    #[test]
    fn needs_the_default_webhook_only_for_api_keys_that_name_none() {
        let without_default = |api_keys: &str, url, secrets| {
            load(&[
                ("WEBHOOKS", WEBHOOKS),
                ("API_KEYS", api_keys),
                ("WEBHOOK_URL", url),
                ("WEBHOOK_SECRETS", secrets),
            ])
        };
        let all_named = api_keys(&[("a", Some("users")), ("b", Some("posts"))]);
        let config = without_default(&all_named, "", "").unwrap();
        let expected = [(Some("posts"), vec!["b"]), (Some("users"), vec!["a"])];
        assert_eq!(scopes(&config), expected);

        let one_unnamed = api_keys(&[("a", Some("users")), ("b", None)]);
        let url = "https://hunter2.example.com";
        let secret = "whsec_AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";
        for (api_keys, url, secrets, expected) in [
            (&one_unnamed, "", "", "SOUS_FILES_WEBHOOK_URL is required\n"),
            (
                &one_unnamed,
                "",
                "",
                "SOUS_FILES_WEBHOOK_SECRETS is required",
            ),
            (
                &all_named,
                url,
                "",
                "SOUS_FILES_WEBHOOK_SECRETS is required with SOUS_FILES_WEBHOOK_URL",
            ),
            (
                &all_named,
                "",
                secret,
                "SOUS_FILES_WEBHOOK_URL is required with SOUS_FILES_WEBHOOK_SECRETS",
            ),
        ] {
            let result = without_default(api_keys, url, secrets);
            let message = result.err().unwrap().to_string();
            assert!(message.contains(expected), "{message}");
            let is_quoted = [url, secret].iter().any(|value| {
                let is_set = !value.is_empty();
                is_set && message.contains(value)
            });
            assert!(!is_quoted, "{message}");
        }
    }

    #[test]
    fn explains_problems_in_webhooks_without_their_values() {
        let named = |webhook| api_keys(&[("web", Some(webhook))]);
        let secret = "\"whsec_AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=\"";
        for (original, replacement, expected) in [
            (
                "https://hunter2.example.com/users",
                "ftp://hunter2",
                "SOUS_FILES_WEBHOOKS webhook users: url must be an http or https URL",
            ),
            (secret, "", "webhook users: secrets must list at least one"),
            (secret, "\"hunter2\"", "webhook users: secrets must list"),
            (
                secret,
                "\"whsec_aHVudGVyMg==\"",
                "webhook users: secrets must list",
            ),
        ] {
            let webhooks = WEBHOOKS.replacen(original, replacement, 1);
            assert_ne!(webhooks, WEBHOOKS);
            let message = problem(&[("WEBHOOKS", &webhooks), ("API_KEYS", &named("users"))]);
            assert!(message.contains(expected), "{message}");
            assert_eq!(message.matches("SOUS_FILES_").count(), 1, "{message}");
        }

        let unknown_field = WEBHOOKS.replacen("[posts]", "secret = \"hunter2\"\n[posts]", 1);
        let message = problem(&[("WEBHOOKS", &unknown_field), ("API_KEYS", &named("users"))]);
        let expected = "SOUS_FILES_WEBHOOKS line 4: expected `url` or `secrets`";
        assert!(message.contains(expected), "{message}");
        assert_eq!(message.matches("SOUS_FILES_").count(), 1, "{message}");

        for (webhooks, expected) in [
            (WEBHOOKS, "key web: webhook may only be posts, users"),
            ("", "key web: webhook needs a table in SOUS_FILES_WEBHOOKS"),
        ] {
            let message = problem(&[("WEBHOOKS", webhooks), ("API_KEYS", &named("other"))]);
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn reads_the_documented_webhooks() {
        let guide =
            include_str!("../../../sous-docs/src/content/docs/sous-files/guides/webhooks.md");
        let reference = include_str!(
            "../../../sous-docs/src/content/docs/sous-files/reference/configuration.md"
        );
        let fill_in = |example: &str| {
            let secret = "whsec_AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";
            let mut example = example.replace("whsec_...", secret);
            for digit in ["a", "b"] {
                let placeholder = "<64 hexadecimal digits>";
                example = example.replacen(placeholder, &digit.repeat(64), 1);
            }
            example
        };
        let buckets = ["users", "posts", "media"].map(|alias| BUCKETS.replace("photos", alias));
        let buckets = buckets.concat();
        let examples: Vec<_> = toml_examples(guide).map(fill_in).collect();
        let [webhooks, separate_buckets, one_bucket] = &examples[..] else {
            panic!("the guide has {} examples", examples.len());
        };
        for api_keys in [separate_buckets, one_bucket] {
            let config = load(&[
                ("BUCKETS", &buckets),
                ("WEBHOOKS", webhooks),
                ("API_KEYS", api_keys),
                ("WEBHOOK_URL", ""),
                ("WEBHOOK_SECRETS", ""),
            ]);
            let expected = [
                (Some("posts"), vec!["posts"]),
                (Some("users"), vec!["users"]),
            ];
            assert_eq!(scopes(&config.unwrap()), expected);
        }

        let mut examples = toml_examples(reference).filter(|example| example.contains("url = "));
        let webhooks = fill_in(examples.next().unwrap());
        let named = api_keys(&[("web", Some("users"))]);
        assert!(load(&[("WEBHOOKS", &webhooks), ("API_KEYS", &named)]).is_ok());
    }
}
