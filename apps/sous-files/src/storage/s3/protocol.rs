//! What sous-files relies on from each provider that speaks S3. The storage guide in sous-docs
//! explains it to users.

use super::signer::{AWS4, Dialect, GOOG4};
use crate::config::Provider;

pub struct Protocol {
    pub dialect: &'static Dialect,
    /// The header that makes a `PUT` fail when the key is taken.
    pub create_only: Option<(&'static str, &'static str)>,
    /// Whether parts can be joined with `If-None-Match: *`, so that this fails when the key
    /// is taken.
    pub joins_create_only: bool,
    /// Whether a `PUT` may carry a SHA-256 and a `HEAD` may ask for it. A provider that
    /// does not know the headers can refuse the whole request.
    pub has_sha256: bool,
    /// Unset when only the ETag identifies the version of a file.
    pub version_id: Option<VersionId>,
}

pub struct VersionId {
    /// The response header that reports it.
    pub header: &'static str,
    /// The query parameter that selects it.
    pub parameter: &'static str,
}

impl Protocol {
    /// Returns `None` for a provider that does not speak S3.
    pub fn of(provider: Provider) -> Option<Self> {
        let basic = Self {
            dialect: &AWS4,
            create_only: None,
            joins_create_only: false,
            has_sha256: false,
            version_id: None,
        };
        let create_only = Some(("if-none-match", "*"));
        let version_id = Some(VersionId {
            header: "x-amz-version-id",
            parameter: "versionId",
        });
        Some(match provider {
            Provider::Azure => return None,
            Provider::Aws | Provider::Seaweedfs => Self {
                create_only,
                joins_create_only: true,
                has_sha256: true,
                version_id,
                ..basic
            },
            Provider::R2 => Self {
                create_only,
                joins_create_only: true,
                has_sha256: true,
                ..basic
            },
            Provider::Ceph => Self {
                create_only,
                has_sha256: true,
                version_id,
                ..basic
            },
            Provider::Wasabi => Self {
                has_sha256: true,
                version_id,
                ..basic
            },
            Provider::B2 => Self {
                version_id,
                ..basic
            },
            Provider::Spaces | Provider::Garage => Self {
                has_sha256: true,
                ..basic
            },
            Provider::Gcs => Self {
                dialect: &GOOG4,
                create_only: Some(("x-goog-if-generation-match", "0")),
                joins_create_only: false,
                has_sha256: false,
                version_id: Some(VersionId {
                    header: "x-goog-generation",
                    parameter: "generation",
                }),
            },
        })
    }
}
