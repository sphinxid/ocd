//! `blob.*` in the `server.experimental` group (2.4.5 `handlers/blob.ts`, `core/src/blob-store.ts`, `oc_core::blob`):
//! a catalog of stored files, served without a flag. Each blob is a `blob_v2` row; its bytes live in one file per
//! SHA-256 under `<data>/blobs/`, shared by rows with the same bytes. Blobs stay until they are deleted.

use oc_core::blob::{InvalidCursor, ListInput, NotFound, Store, WriteError, WriteOptions, METADATA_LIMIT};
use oc_server::generated as api;
use oc_server::{ApiError, BlobContent, BlobCreateRequest};

use crate::engine::Engine;
use crate::util::from_json;

fn missing(error: NotFound) -> ApiError {
    ApiError::blob_not_found(error.id)
}

fn info(blob: &oc_core::blob::Info) -> Result<api::BlobInfo, ApiError> {
    from_json(blob.to_value())
}

impl Engine {
    /// The blob store on this server's database and data folder.
    pub fn blobs(&self) -> Store {
        Store::new(self.app.db.clone(), self.app.global.data.clone())
    }

    /// `list`: newest first, a page at a time.
    pub async fn blob_list(&self, req: api::ExperimentalBlobListRequest) -> Result<api::BlobListResponse, ApiError> {
        let input = ListInput { session_id: req.session_id, mime: req.mime, limit: req.limit, cursor: req.cursor };
        let page = self.blobs().list(input).map_err(|InvalidCursor| ApiError::invalid_cursor(InvalidCursor.to_string()))?;
        from_json(page.to_value())
    }

    /// `create`: the session is checked only here, so a deleted session's blobs are kept and still listed by its ID.
    pub async fn blob_create(&self, req: BlobCreateRequest) -> Result<api::BlobInfo, ApiError> {
        if let Some(id) = &req.session_id {
            self.session(id)?;
        }
        let options = WriteOptions { session_id: req.session_id, name: req.name, mime: req.content_type };
        match self.blobs().write(req.body, options).await {
            Ok(blob) => info(&blob),
            Err(WriteError::Unavailable(message)) => Err(ApiError::service_unavailable(message, Some("blob".into()))),
            // The body broke off before it ended, which is the client's doing; no blob was stored.
            Err(WriteError::Stream(_)) => Err(ApiError::invalid_request("The upload ended before its body was complete")),
        }
    }

    pub async fn blob_get(&self, id: &str) -> Result<api::BlobInfo, ApiError> {
        info(&self.blobs().get(id).map_err(missing)?)
    }

    /// `update`: a new name or metadata; metadata is at most 100 KB as JSON.
    pub async fn blob_update(&self, id: &str, body: api::BlobUpdatePayload) -> Result<api::BlobInfo, ApiError> {
        let metadata = match body.metadata {
            Some(metadata) => {
                let value = serde_json::Value::Object(metadata);
                if value.to_string().len() > METADATA_LIMIT {
                    return Err(ApiError::invalid_request(format!("metadata must be at most {METADATA_LIMIT} bytes as JSON"))
                        .with_field("metadata"));
                }
                Some(value)
            }
            None => None,
        };
        info(&self.blobs().update(id, body.name, metadata).map_err(missing)?)
    }

    /// `remove`: the file goes with the last row that names its hash. A blob a session still references answers
    /// `409 ConflictError` naming it (2.6.4).
    pub async fn blob_remove(&self, id: &str) -> Result<(), ApiError> {
        self.blobs().remove(id).map_err(|error| match error {
            oc_core::blob::RemoveError::NotFound(error) => missing(error),
            oc_core::blob::RemoveError::InUse { id } => ApiError::conflict(format!("Blob {id} is still referenced by a session"), Some(id)),
        })
    }

    /// `content`: the file and what the response needs to serve it (validators, ranges).
    pub async fn blob_content(&self, id: &str) -> Result<BlobContent, ApiError> {
        let (blob, path) = self.blobs().content(id).map_err(missing)?;
        Ok(BlobContent { path, mime: blob.mime, bytes: blob.bytes })
    }
}
