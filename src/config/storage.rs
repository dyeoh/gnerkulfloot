//! The `[storage]` section: where product images are kept, picked with
//! `adapter` (`local` or `s3`).

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Where uploaded images are stored, picked with `adapter`. Not `Debug`: holds keys.
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
#[serde(tag = "adapter", rename_all = "snake_case")]
pub enum StorageConfig {
    /// A directory on this server, served by the app at `/media`. Fine for one
    /// instance; with several, use `s3` so every instance sees every image.
    Local {
        /// Directory the images are written to. Default `media`, relative to
        /// the working directory. Must be writable, and kept across restarts.
        #[serde(default = "default_media_path")]
        path: PathBuf,
        /// Where browsers fetch files from. Make it absolute (`https://api.example.com/media`)
        /// when the storefront runs on another domain.
        #[serde(default = "default_media_url")]
        public_base_url: String,
    },
    /// Any S3-compatible bucket: AWS S3, Cloudflare R2, DigitalOcean Spaces, MinIO.
    S3 {
        /// The bucket's name.
        bucket: String,
        /// `auto` for R2; the datacenter (e.g. `sgp1`) for DO Spaces.
        region: String,
        /// Leave unset for AWS. R2: `https://<account>.r2.cloudflarestorage.com`.
        /// Spaces: `https://<region>.digitaloceanspaces.com`.
        endpoint: Option<String>,
        /// Access key with read and write rights on the bucket.
        access_key_id: String,
        /// The access key's secret. Keep it in an env var.
        secret_access_key: String,
        /// Public URL of the bucket or its CDN; image URLs are built from it.
        public_base_url: String,
        /// Needed for MinIO over plain http in development.
        #[serde(default)]
        allow_http: bool,
    },
}

fn default_media_path() -> PathBuf {
    PathBuf::from("media")
}

fn default_media_url() -> String {
    "/media".into()
}

impl Default for StorageConfig {
    fn default() -> Self {
        StorageConfig::Local {
            path: default_media_path(),
            public_base_url: default_media_url(),
        }
    }
}
