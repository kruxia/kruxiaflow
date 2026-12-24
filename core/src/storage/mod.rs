mod error;
mod file_rows;
mod models;
mod postgres_storage;
mod s3_storage;

pub use error::{Result, StorageError};
pub use models::{FileMetadata, FileReference};
pub use postgres_storage::PostgresStorage;
pub use s3_storage::{S3Config, S3Storage};

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::Stream;
use std::pin::Pin;
use uuid::Uuid;

/// WorkflowStorage interface for file management
///
/// This interface abstracts storage operations to support multiple backends:
/// - PostgreSQL Large Objects (`PostgresStorage`, default)
/// - S3-compatible object storage (`S3Storage`)
/// - Filesystem storage (Post-MVP)
///
/// File metadata lives in the PostgreSQL `workflow_files` table for every
/// backend; only the content location differs.
#[async_trait]
pub trait WorkflowStorage: Send + Sync {
    /// Upload a file (streaming, no full memory load)
    async fn upload_file(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
        filename: &str,
        content_type: Option<&str>,
        data: Pin<
            Box<dyn Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + Unpin>,
        >,
    ) -> Result<FileMetadata>;

    /// Download a file (streaming, no full memory load)
    async fn download_file(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
        filename: &str,
    ) -> Result<Pin<Box<dyn Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send>>>;

    /// Get file metadata without downloading content
    async fn get_file_metadata(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
        filename: &str,
    ) -> Result<FileMetadata>;

    /// List all files for an activity
    async fn list_files(&self, workflow_id: Uuid, activity_key: &str) -> Result<Vec<FileMetadata>>;

    /// Delete a specific file. Returns whether there was one: deleting a
    /// file that does not exist is not an error.
    ///
    /// On an error the call can be made again: whatever was not removed is
    /// still listed.
    async fn delete_file(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
        filename: &str,
    ) -> Result<bool>;

    /// Delete all of a workflow's files, whichever activity wrote them.
    /// Returns how many there were. On an error, as for `delete_file`.
    async fn delete_workflow_files(&self, workflow_id: Uuid) -> Result<u64>;

    /// Get a file reference (path or URL) for activity consumption
    /// This returns a reference that the activity can use to access the file
    async fn get_file_reference(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
        filename: &str,
    ) -> Result<String>;
}
