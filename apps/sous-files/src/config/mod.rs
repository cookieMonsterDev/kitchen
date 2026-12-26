//! Process configuration, read once at startup from environment variables.

mod api_keys;
mod buckets;
mod database;
mod env;
mod processing;
mod recipes;
mod secret;
mod telemetry;
mod webhook;

use std::{
    collections::BTreeMap,
    ffi::OsString,
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    path::PathBuf,
    time::Duration,
};

use tracing_subscriber::EnvFilter;

use crate::recipes::Recipes;
use env::EnvReader;

pub use api_keys::{ApiKey, SecretHash};
pub use buckets::{BucketConfig, MAX_PARTS, Provider};
pub use database::DatabaseConfig;
#[cfg(test)]
pub use processing::ClassSettings;
pub use processing::{ProcessingSettings, Role};
pub use secret::Secret;
pub use telemetry::TelemetryConfig;
pub use webhook::WebhookConfig;

/// The longest expiry S3 accepts for a presigned URL.
const MAX_URL_LIFETIME_SECONDS: u32 = 7 * 24 * 60 * 60;

pub struct Config {
    pub listen_addr: SocketAddr,
    pub database: DatabaseConfig,
    /// Buckets by alias.
    pub buckets: BTreeMap<String, BucketConfig>,
    pub api_keys: Vec<ApiKey>,
    pub webhook: WebhookConfig,
    pub uploads: UploadSettings,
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
    pub grace_period: Duration,
    /// Delay of the first scheduled check. Later delays double.
    pub first_check_after: Duration,
    /// Limits the scheduled checks this node starts for each bucket.
    pub scheduled_checks_per_second: NonZeroU32,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid configuration:\n  - {}", .0.join("\n  - "))]
pub struct ConfigError(Vec<String>);

/// Reads only the listen address, for the health probe of a running node.
pub fn listen_addr_from_env() -> Result<SocketAddr, ConfigError> {
    let mut env = EnvReader::new(std::env::vars_os());
    let address = listen_addr(&mut env);
    match env.finish() {
        (problems, _) if problems.is_empty() => Ok(address),
        (problems, _) => Err(ConfigError(problems)),
    }
}

fn listen_addr(env: &mut EnvReader) -> SocketAddr {
    env.parsed(
        "LISTEN_ADDR",
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
    )
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_variables(std::env::vars_os())
    }

    fn from_variables(
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, ConfigError> {
        let mut env = EnvReader::new(variables);

        let listen_addr = listen_addr(&mut env);
        let database = database::read(&mut env);
        let buckets = env
            .toml("BUCKETS")
            .and_then(|entries| resolved(&mut env, "BUCKETS", buckets::resolve(entries)));
        let api_keys = env.toml("API_KEYS").and_then(|entries| {
            let aliases = buckets.iter().flat_map(BTreeMap::keys);
            // Without valid buckets every reference to one would be reported too.
            buckets.as_ref()?;
            resolved(&mut env, "API_KEYS", api_keys::resolve(entries, aliases))
        });
        let webhook = webhook::read(&mut env);
        let uploads = upload_settings(&mut env);
        let role = env.parsed("ROLE", Role::All);
        let recipes = env
            .optional_toml("RECIPES")
            .and_then(|document| resolved(&mut env, "RECIPES", recipes::resolve(document)))
            .unwrap_or_default();
        let processing = processing::settings(&mut env);
        let temp_dir = processing::temp_dir(&mut env);
        let max_concurrent_requests = env.parsed("MAX_CONCURRENT_REQUESTS", non_zero(1024)).get();
        let lease_duration = seconds(env.parsed("LEASE_SECONDS", non_zero(30)));
        let telemetry = telemetry::read(&mut env);
        let log_filter = env.parsed("LOG", EnvFilter::new("info"));
        let shutdown_timeout =
            Duration::from_secs(env.parsed("SHUTDOWN_TIMEOUT_SECONDS", 30_u32).into());

        let (problems, unknown_variables) = env.finish();
        let (Some(buckets), Some(api_keys), Some(webhook), true) =
            (buckets, api_keys, webhook, problems.is_empty())
        else {
            return Err(ConfigError(problems));
        };
        Ok(Self {
            listen_addr,
            database,
            buckets,
            api_keys,
            webhook,
            uploads,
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

fn resolved<T>(env: &mut EnvReader, name: &str, result: Result<T, String>) -> Option<T> {
    result.map_err(|problem| env.problem(name, problem)).ok()
}

fn non_zero(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("the default is not zero")
}

fn seconds(value: NonZeroU32) -> Duration {
    Duration::from_secs(value.get().into())
}

fn upload_settings(env: &mut EnvReader) -> UploadSettings {
    let url_lifetime = env.parsed("UPLOAD_URL_LIFETIME_SECONDS", non_zero(3600));
    if url_lifetime.get() > MAX_URL_LIFETIME_SECONDS {
        env.problem(
            "UPLOAD_URL_LIFETIME_SECONDS",
            format!("must be at most {MAX_URL_LIFETIME_SECONDS}"),
        );
    }
    UploadSettings {
        url_lifetime: seconds(url_lifetime),
        grace_period: Duration::from_secs(env.parsed("UPLOAD_GRACE_SECONDS", 3600_u32).into()),
        first_check_after: seconds(env.parsed("FIRST_CHECK_SECONDS", non_zero(30))),
        scheduled_checks_per_second: env.parsed("SCHEDULED_CHECKS_PER_SECOND", non_zero(50)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        media::{ImageFormat, OutputFormat},
        recipes::JobSpec,
    };

    const BUCKETS: &str = r#"[photos]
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
    fn load(changes: &[(&str, &str)]) -> Result<Config, ConfigError> {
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
        assert_eq!(config.webhook.keys[0].len(), 24);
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
                "web = 'x, expected hunter2'",
                "line 1: expected a table",
            ),
            (
                "API_KEYS",
                "[web]\n'x, expected hunter2' = 1",
                "line 2: expected one of `secret_sha256`, `buckets`",
            ),
            (
                "API_KEYS",
                "[web]\nbuckets = 'hunter2'",
                "line 2: expected a list",
            ),
            (
                "API_KEYS",
                "[web]\nbuckets = [\n'a',\n{ hunter2 = 1 }]",
                "line 4: expected a string",
            ),
            (
                "API_KEYS",
                "[web]\nrequests_per_second = 'hunter2'",
                "line 2: expected a whole number from 1 to 4294967295",
            ),
            (
                "API_KEYS",
                "[web]\nmax_waiting_uploads = 5000000000",
                "line 2: expected a whole number from 0 to 4294967295",
            ),
            ("API_KEYS", "[web]", "line 1: missing field `secret_sha256`"),
            ("API_KEYS", "[hunter2]\n[hunter2]", "line 2: duplicate key"),
            (
                "API_KEYS",
                "[web]\nhunter2 = 1\nhunter2.a = 2",
                "line 3: is not valid TOML for this setting",
            ),
            ("API_KEYS", "[web]\nhunter2", "line 2: expected `=`"),
            (
                "API_KEYS",
                "web.secret_sha256 = hunter2",
                "line 1: expected a valid value, with quotes if it is a string",
            ),
            (
                "API_KEYS",
                "[web]\nsecret_sha256 = 'hunter2",
                "line 2: expected `'`",
            ),
            (
                "BUCKETS",
                "photos.provider = 'hunter2'",
                "line 1: expected one of `aws`, `r2`",
            ),
            (
                "BUCKETS",
                "photos.provider = 7",
                "line 1: expected a string",
            ),
            (
                "BUCKETS",
                "photos.provider = { hunter2 = 1 }",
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
                "photos.max_file_bytes = 'hunter2'",
                "line 1: expected a whole number from 0 to 18446744073709551615",
            ),
            (
                "BUCKETS",
                "photos.max_file_bytes = 010",
                "line 1: is not valid TOML for this setting",
            ),
            (
                "BUCKETS",
                "photos.max_file_bytes = 1__0",
                "line 1: is not valid TOML for this setting",
            ),
            (
                "BUCKETS",
                "photos.max_file_bytes = 5GB",
                "line 1: expected a valid value, with quotes if it is a string",
            ),
            (
                "BUCKETS",
                "photos.keep_rejected = yes",
                "line 1: expected a valid value, with quotes if it is a string",
            ),
            (
                "BUCKETS",
                "photos.keep_rejected = 'hunter2'",
                "line 1: expected a boolean",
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
                "line 3: expected one of `thumbnail`, `convert`, `hls`",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\n[[recipe.job]]\nname = 'b'\nkind = 7",
                "line 3: expected a string",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\n[[recipe.job]]\nname = 'b'\nkind = 'hls'\nhunter2 = 1",
                "line 3: expected `resolutions`",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\n[[recipe.job]]\nname = 'b'\nkind = 'hls'\nresolutions = ['hunter2']",
                "line 3: expected a whole number from 0 to 4294967295",
            ),
            (
                "RECIPES",
                "[[recipe]]\nname = 'a'\n[[recipe.job]]\nname = 'b'\nkind = 'thumbnail'\nsizes = [1]\nformat = 7",
                "line 3: expected a string",
            ),
        ] {
            let message = problem(&[(name, toml)]);
            let expected = format!("SOUS_FILES_{name} {expected}");
            assert!(message.contains(&expected), "{toml}: {message}");
        }
    }

    /// The example in the processing guide of sous-docs.
    fn documented_recipes() -> &'static str {
        include_str!("../../../sous-docs/src/content/docs/sous-files/guides/processing.md")
            .split("```")
            .find_map(|block| block.strip_prefix("toml\n"))
            .unwrap()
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
        };
        let web = JobSpec::Convert {
            format: OutputFormat::Image(ImageFormat::Avif),
        };
        assert_eq!(jobs, [("thumbnail", &thumbnail), ("web", &web)]);
        let stream = JobSpec::Hls {
            resolutions: vec![1080, 720, 360],
        };
        assert_eq!(recipes.matching("video/mp4").unwrap().jobs[1].spec, stream);
        assert!(recipes.named("avatar").unwrap().patterns.is_empty());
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
    fn reads_telemetry_headers_only_for_enabled_telemetry() {
        let headers = "Authorization=Basic%20aHVudGVyMg==, x-team = a%2Cb ,";
        assert!(load(&[]).unwrap().telemetry.is_none());
        let is_ignored = load(&[("OTEL_HEADERS", headers)])
            .unwrap()
            .telemetry
            .is_none();
        assert!(is_ignored);

        let config = load(&[("OTEL_ENABLED", "true"), ("OTEL_HEADERS", headers)]).unwrap();
        let headers: Vec<_> = config
            .telemetry
            .as_ref()
            .unwrap()
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.expose()))
            .collect();
        let expected = [("authorization", "Basic aHVudGVyMg=="), ("x-team", "a,b")];
        assert_eq!(headers, expected);
    }

    #[test]
    fn rejects_invalid_telemetry_settings_without_quoting_them() {
        for headers in [
            "hunter2",
            "=hunter2",
            "x-token=",
            "x token=hunter2",
            "x-token=hunter2%0A",
            "x-token=hunter2%FF",
        ] {
            let message = problem(&[("OTEL_ENABLED", "true"), ("OTEL_HEADERS", headers)]);
            assert!(
                message.contains("SOUS_FILES_OTEL_HEADERS must"),
                "{message}"
            );
        }
        let message = problem(&[("OTEL_ENABLED", "yes")]);
        assert!(message.contains("SOUS_FILES_OTEL_ENABLED is"), "{message}");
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
}
