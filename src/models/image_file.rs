//! DEV ONLY: image metadata as JSON files on the local disk.
//!
//! Selected by `imageMetadata.storage: "file"`, which the service refuses at
//! startup unless `imageMetadata.allowLocalDisk` is also true
//! (`ImageMetadataConfig::resolve_storage`). State on a container's disk is lost
//! on every roll and split across replicas, so deployed configs use `"db"`.
//! The architecture tests confine local-disk writes to this module and its
//! construction to `main.rs`.

use anyhow::{Context, Result};
use async_trait::async_trait;
use std::path::PathBuf;
use tokio::fs;
use tracing::{error, warn};
use uuid::Uuid;

use super::image::{ImageBackend, ImageRecord};

pub struct FileBackend {
    parent_path: String,
}

impl FileBackend {
    pub fn new(parent_path: String) -> Self {
        Self { parent_path }
    }

    fn path_for(&self, id: &str) -> PathBuf {
        PathBuf::from(&self.parent_path).join(format!("{}.json", id))
    }
}

#[async_trait]
impl ImageBackend for FileBackend {
    #[tracing::instrument(skip_all, name = "db.image.get", fields(db.system.name = "filesystem"))]
    async fn get(&self, id: &str) -> Result<Option<ImageRecord>> {
        // As in the db backend. It also keeps an id from naming a file elsewhere.
        if id.parse::<Uuid>().is_err() {
            return Ok(None);
        }
        let path = self.path_for(id);
        match fs::read_to_string(&path).await {
            Ok(json) => {
                let record: ImageRecord = serde_json::from_str(&json)
                    .with_context(|| format!("Failed to parse image JSON for id={}", id))?;
                Ok(Some(record))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => {
                error!("Error loading image details for id={}: {}", id, e);
                Err(e).with_context(|| format!("Failed to read image file for id={}", id))
            }
        }
    }

    /// One file per image, so there is no single read to batch: this reads each
    /// file in turn. Fine for the dev-only backend it is.
    #[tracing::instrument(skip_all, name = "db.image.get_many", fields(db.system.name = "filesystem"))]
    async fn get_many(&self, ids: &[Uuid]) -> Result<Vec<ImageRecord>> {
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(record) = self.get(&id.to_string()).await? {
                records.push(record);
            }
        }
        Ok(records)
    }

    #[tracing::instrument(skip_all, name = "db.image.upsert", fields(db.system.name = "filesystem"))]
    async fn upsert(&self, image: ImageRecord) -> Result<ImageRecord> {
        let id = image.id.unwrap_or_else(Uuid::new_v4);
        let record = ImageRecord {
            id: Some(id),
            ..image
        };
        let id_str = id.to_string();
        let path = self.path_for(&id_str);
        let json = serde_json::to_string(&record)
            .with_context(|| format!("Failed to serialise image id={}", id_str))?;
        fs::write(&path, json)
            .await
            .with_context(|| format!("Failed to write image file for id={}", id_str))
            .map_err(|e| {
                warn!("Error saving image id={}: {}", id_str, e);
                e
            })?;
        Ok(record)
    }
}
