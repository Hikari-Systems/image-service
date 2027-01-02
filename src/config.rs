use anyhow::{Context, Result};
use hs_utils::config::{
    deser_i64_or_str, deser_opt_bool_or_str, deser_opt_i32_or_str, deser_u32_or_str,
    load_layered_value,
};
pub use hs_utils::db::DbConfig;
use serde::{de::Error as _, Deserialize, Deserializer};
use serde_json::Value;
use std::collections::HashMap;

pub use hs_utils::config::{LogConfig, ServerConfig};

// ── Structs mirror the original TypeScript config.json exactly ──────────────

#[derive(Debug, Deserialize, Clone)]
pub struct ImageMetadataConfig {
    #[serde(rename = "parentPath", default = "default_metadata_path")]
    pub parent_path: String,
    /// `"db"` (Postgres, the only production backend) or `"file"` (JSON files
    /// under `parentPath`, a local-development convenience that is refused unless
    /// `allowLocalDisk` is also set). See [`Self::resolve_storage`].
    #[serde(default = "default_storage")]
    pub storage: String,
    /// Dev-only opt-in for `storage: "file"`. Off by default, so a deployed config
    /// that selects local-disk metadata refuses to start instead of silently keeping
    /// state on the container's disk (lost on every roll, split across replicas).
    #[serde(
        rename = "allowLocalDisk",
        default,
        deserialize_with = "deser_opt_bool_or_str"
    )]
    pub allow_local_disk: Option<bool>,
}

/// Where image metadata lives, once the config has been checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataStorage {
    /// PostgreSQL. The production backend.
    Db,
    /// JSON files on the local disk. Local development only.
    DevLocalDisk,
}

impl ImageMetadataConfig {
    /// Validate `storage` against the `allowLocalDisk` gate. `"file"` without the
    /// gate, and any unknown value, are startup errors: falling back to local disk
    /// on a typo is exactly the silent failure this exists to prevent.
    pub fn resolve_storage(&self) -> Result<MetadataStorage> {
        match self.storage.trim() {
            "db" => Ok(MetadataStorage::Db),
            "file" if self.allow_local_disk.unwrap_or(false) => Ok(MetadataStorage::DevLocalDisk),
            "file" => anyhow::bail!(
                "imageMetadata.storage is \"file\" (metadata on the container's local disk), \
                 which is for local development only; set it to \"db\", or set \
                 imageMetadata.allowLocalDisk=true if this really is a dev machine"
            ),
            other => anyhow::bail!(
                "imageMetadata.storage must be \"db\" (or \"file\" with \
                 imageMetadata.allowLocalDisk=true for local development), got {other:?}"
            ),
        }
    }
}

fn default_metadata_path() -> String {
    "/metadata".to_string()
}
fn default_storage() -> String {
    "db".to_string()
}

#[derive(Debug, Deserialize, Clone)]
pub struct UploadConfig {
    /// The largest image `POST /api/image/{category}` accepts, in bytes. It is written to the
    /// node's disk and then read into memory for S3, so there has to be an end to it.
    #[serde(
        rename = "maxBytes",
        default = "default_max_upload_bytes",
        deserialize_with = "deser_byte_limit"
    )]
    pub max_bytes: u64,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            max_bytes: default_max_upload_bytes(),
        }
    }
}

/// 64 MiB.
fn default_max_upload_bytes() -> u64 {
    64 * 1024 * 1024
}

/// A positive number of bytes, as a number or a string. Zero or less is an error rather
/// than "no limit" or "refuse everything".
fn deser_byte_limit<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    match u64::try_from(deser_i64_or_str(d)?) {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(D::Error::custom("must be a positive number of bytes")),
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct ImageMagickConfig {
    #[serde(default = "default_magick_bin")]
    pub bin: String,
}

fn default_magick_bin() -> String {
    "/usr/local/bin/magick".to_string()
}

#[derive(Deserialize, Clone, Default)]
pub struct S3Config {
    #[serde(rename = "bucketName", default)]
    pub bucket_name: String,
    #[serde(rename = "accessKeyId", default)]
    pub access_key_id: String,
    #[serde(rename = "secretAccessKey", default)]
    pub secret_access_key: String,
    #[serde(default = "default_region")]
    pub region: String,
    /// Override the S3 endpoint — set this to point at MinIO or another S3-compatible
    /// server for local testing. Empty means the real AWS endpoint for the region.
    #[serde(rename = "endpointUrl", default)]
    pub endpoint_url: String,
    /// Path-style addressing (`host/bucket/key` rather than `bucket.host/key`).
    /// Defaults to on whenever `endpointUrl` is set, since S3-compatible servers are
    /// rarely reachable under per-bucket subdomains.
    #[serde(
        rename = "forcePathStyle",
        default,
        deserialize_with = "deser_opt_bool_or_str"
    )]
    pub force_path_style: Option<bool>,
}

impl S3Config {
    pub fn force_path_style(&self) -> bool {
        self.force_path_style
            .unwrap_or(!self.endpoint_url.trim().is_empty())
    }
}

fn default_region() -> String {
    "us-east-1".to_string()
}

#[derive(Deserialize, Clone, Default)]
pub struct CloudfrontConfig {
    #[serde(default)]
    pub url: String,
    #[serde(
        rename = "expirySeconds",
        default = "default_expiry",
        deserialize_with = "deser_i64_or_str"
    )]
    pub expiry_seconds: i64,
    #[serde(rename = "keypairId", default)]
    pub keypair_id: String,
    #[serde(rename = "privateKey", default)]
    pub private_key: String,
    #[serde(rename = "privateKeyFile", default)]
    pub private_key_file: String,
}

fn default_expiry() -> i64 {
    10100
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct SizeConfig {
    #[serde(deserialize_with = "deser_opt_i32_or_str", default)]
    pub width: Option<i32>,
    #[serde(deserialize_with = "deser_opt_i32_or_str", default)]
    pub height: Option<i32>,
    #[serde(rename = "mimeType")]
    pub mime_type: Option<String>,
    pub extension: Option<String>,
    #[serde(rename = "extraOpts", default)]
    pub extra_opts: String,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct ResizeConfig {
    #[serde(default = "default_processing")]
    pub processing: String,
    #[serde(rename = "sizeKeys", default)]
    pub size_keys: String,
    #[serde(
        rename = "memoryLimit",
        default = "default_memory_limit",
        deserialize_with = "deser_u32_or_str"
    )]
    pub memory_limit: u32,
    #[serde(
        rename = "mapLimit",
        default = "default_map_limit",
        deserialize_with = "deser_u32_or_str"
    )]
    pub map_limit: u32,
    #[serde(default)]
    pub original: SizeConfig,
    /// The background pass that finishes what an upload deferred. Like
    /// [`Self::original`], a **named** field, so serde consumes it before the
    /// flattened `sizes` map — which makes `transcodeSweep` a reserved word: it
    /// can never be a size key, and must never appear in `sizeKeys` or a
    /// `scalingSets` entry.
    #[serde(rename = "transcodeSweep", default)]
    pub transcode_sweep: TranscodeSweepConfig,
    /// Named size configs (small, medium, large, etc.) captured via flatten.
    #[serde(flatten)]
    pub sizes: HashMap<String, SizeConfig>,
    #[serde(rename = "scalingSets", default)]
    pub scaling_sets: HashMap<String, String>,
}

/// The background pass that completes variants an upload deferred.
///
/// Without it, `resize.processing: "deferred"` — the shipped default — has no
/// completion path whatsoever: nothing but an explicit
/// `POST /api/image/{id}/transcode` ever produces those variants, so they simply
/// never appear.
#[derive(Debug, Deserialize, Clone)]
pub struct TranscodeSweepConfig {
    /// Off unless asked for: it spends CPU on a schedule.
    #[serde(default, deserialize_with = "deser_opt_bool_or_str")]
    pub enabled: Option<bool>,
    /// Seconds between passes.
    #[serde(
        rename = "intervalSeconds",
        default = "default_sweep_interval",
        deserialize_with = "deser_u32_or_str"
    )]
    pub interval_seconds: u32,
    /// Images claimed per pass. Deliberately small: transcoding competes with live
    /// uploads for the same cores, and the point of deferring was to keep that work
    /// off the request path, not to move a stampede somewhere else.
    #[serde(
        rename = "batchSize",
        default = "default_sweep_batch",
        deserialize_with = "deser_u32_or_str"
    )]
    pub batch_size: u32,
    /// How long a claim is held before another node may retry the image.
    ///
    /// This is a **lease, not a flag**. A boolean "in progress" marker strands a row
    /// forever when the node holding it dies mid-transcode — routine on a spot fleet
    /// — whereas an expiring lease makes the work retryable with no operator
    /// involvement. It must comfortably exceed the slowest plausible transcode, or
    /// two nodes will duplicate work instead of skipping it.
    #[serde(
        rename = "leaseSeconds",
        default = "default_sweep_lease",
        deserialize_with = "deser_u32_or_str"
    )]
    pub lease_seconds: u32,
}

impl Default for TranscodeSweepConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            interval_seconds: default_sweep_interval(),
            batch_size: default_sweep_batch(),
            lease_seconds: default_sweep_lease(),
        }
    }
}

impl TranscodeSweepConfig {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }
}

fn default_processing() -> String {
    "deferred".to_string()
}
fn default_memory_limit() -> u32 {
    32
}
fn default_map_limit() -> u32 {
    32
}
fn default_sweep_interval() -> u32 {
    60
}
fn default_sweep_batch() -> u32 {
    2
}
fn default_sweep_lease() -> u32 {
    300
}

impl ResizeConfig {
    pub fn size_keys_for_category(&self, category: &str) -> Vec<String> {
        let keys_str = if category.is_empty() {
            self.size_keys.clone()
        } else {
            // Case-insensitive: callers pass the category lowercased (uploads store it
            // lowercased), but scaling-set keys come from config verbatim, and `__` env
            // overrides such as `resize__scalingSets__userIcon` keep their camelCase. An
            // exact `get` silently missed every camelCase set and fell back to `sizeKeys`,
            // which also dropped any `forceImmediateResize` key outside that default set.
            self.scaling_sets
                .get(category)
                .or_else(|| {
                    self.scaling_sets
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(category))
                        .map(|(_, v)| v)
                })
                .cloned()
                .unwrap_or_else(|| self.size_keys.clone())
        };
        keys_str
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn get_size(&self, key: &str) -> Option<&SizeConfig> {
        self.sizes.get(key)
    }
}

#[derive(Deserialize, Clone, Default)]
#[allow(dead_code)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(rename = "imageMetadata", default)]
    pub image_metadata: ImageMetadataConfig,
    #[serde(default)]
    pub imagemagick: ImageMagickConfig,
    #[serde(rename = "uploadDir", default)]
    pub upload_dir: String,
    #[serde(default)]
    pub upload: UploadConfig,
    #[serde(default)]
    pub s3: S3Config,
    #[serde(default)]
    pub cloudfront: CloudfrontConfig,
    #[serde(default)]
    pub db: DbConfig,
    #[serde(default)]
    pub resize: ResizeConfig,
    #[serde(default)]
    pub otel: hs_utils::otel::OtelConfig,
}

impl Default for ImageMetadataConfig {
    fn default() -> Self {
        Self {
            parent_path: default_metadata_path(),
            storage: default_storage(),
            allow_local_disk: None,
        }
    }
}
impl Default for ImageMagickConfig {
    fn default() -> Self {
        Self {
            bin: default_magick_bin(),
        }
    }
}

impl AppConfig {
    /// Load configuration via `hs_utils::config::load_layered_value`, in priority
    /// order (lowest → highest):
    ///
    /// 1. `/app/config.json` if present, else `config.json` in the working directory
    /// 2. `${CONFIG_PATH:-/sandbox}/config.json` — deep-merged on top; ignored if absent
    /// 3. Env vars with `__` separator, e.g. `s3__bucketName=my-bucket`
    /// 4. `[SECRET]:/path` indirections resolved on the final values (so a secret
    ///    supplied through an env var is resolved too)
    pub fn load() -> Result<Self> {
        let root: Value = load_layered_value()?;
        serde_json::from_value(root).context("Failed to deserialise config")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resize_with_sets(sets: &[(&str, &str)]) -> ResizeConfig {
        ResizeConfig {
            size_keys: "small,medium,large".to_string(),
            scaling_sets: sets
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn scaling_set_lookup_ignores_case() {
        // Env overrides keep camelCase keys; uploads look categories up lowercased.
        let r = resize_with_sets(&[
            ("blenderFrame", "frame480,frame960"),
            ("auctionphoto", "a,b"),
        ]);
        assert_eq!(
            r.size_keys_for_category("blenderframe"),
            ["frame480", "frame960"]
        );
        assert_eq!(
            r.size_keys_for_category("blenderFrame"),
            ["frame480", "frame960"]
        );
        assert_eq!(r.size_keys_for_category("auctionphoto"), ["a", "b"]);
    }

    #[test]
    fn unknown_or_empty_category_falls_back_to_size_keys() {
        let r = resize_with_sets(&[("userIcon", "smallSquare,largeSquare")]);
        assert_eq!(
            r.size_keys_for_category("nosuch"),
            ["small", "medium", "large"]
        );
        assert_eq!(r.size_keys_for_category(""), ["small", "medium", "large"]);
    }

    fn metadata(storage: &str, allow: Option<bool>) -> ImageMetadataConfig {
        ImageMetadataConfig {
            storage: storage.to_string(),
            allow_local_disk: allow,
            ..Default::default()
        }
    }

    #[test]
    fn db_storage_is_accepted() {
        assert_eq!(
            metadata("db", None).resolve_storage().unwrap(),
            MetadataStorage::Db
        );
        assert_eq!(
            metadata(" db ", Some(true)).resolve_storage().unwrap(),
            MetadataStorage::Db
        );
    }

    #[test]
    fn file_storage_needs_the_dev_opt_in() {
        assert!(metadata("file", None).resolve_storage().is_err());
        assert!(metadata("file", Some(false)).resolve_storage().is_err());
        assert_eq!(
            metadata("file", Some(true)).resolve_storage().unwrap(),
            MetadataStorage::DevLocalDisk
        );
    }

    #[test]
    fn unknown_storage_is_refused_rather_than_falling_back_to_disk() {
        assert!(metadata("fiel", Some(true)).resolve_storage().is_err());
        assert!(metadata("", None).resolve_storage().is_err());
    }

    #[test]
    fn committed_config_is_production_safe() {
        let root = hs_utils::config::load_layered_from("config.json", "/nonexistent").unwrap();
        let cfg: AppConfig = serde_json::from_value(root).unwrap();
        assert_eq!(
            cfg.image_metadata.resolve_storage().unwrap(),
            MetadataStorage::Db
        );
        assert_eq!(ImageMetadataConfig::default().storage, "db");
        assert_eq!(cfg.upload.max_bytes, 64 * 1024 * 1024);
    }

    /// Env overrides arrive as strings, and no value may mean "unlimited".
    #[test]
    fn the_upload_limit_takes_a_string_and_refuses_zero() {
        let parse =
            |v| serde_json::from_value::<UploadConfig>(serde_json::json!({ "maxBytes": v }));
        assert_eq!(parse("1048576").unwrap().max_bytes, 1_048_576);
        assert!(parse("0").is_err());
        assert!(parse("-1").is_err());
    }

    /// The deployed shape: `server__apiKey=[SECRET]:/run/secrets/…` must reach the
    /// config as the file's contents, not the literal indirection (secrets are
    /// resolved after the `__` env overrides are applied).
    #[test]
    fn env_override_holding_a_secret_indirection_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("image-service-api-key");
        std::fs::write(&secret, "s3cr3t-key\n").unwrap();
        // A variable no other test reads, so setting it cannot leak into them.
        std::env::set_var("server__apiKey", format!("[SECRET]:{}", secret.display()));
        let root = hs_utils::config::load_layered_from("config.json", "/nonexistent");
        std::env::remove_var("server__apiKey");
        let cfg: AppConfig = serde_json::from_value(root.unwrap()).unwrap();
        assert_eq!(cfg.server.api_key.trim(), "s3cr3t-key");
    }
}
