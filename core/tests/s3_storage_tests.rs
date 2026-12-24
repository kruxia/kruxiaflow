//! The s3 storage provider, against an object store kept in memory.
//!
//! The store here can be told to refuse deletes, and to have a file uploaded
//! while a delete is under way, which a real bucket cannot be made to do on
//! request.

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{self, BoxStream, Stream, StreamExt};
use kruxiaflow_core::storage::{PostgresStorage, S3Storage, StorageError, WorkflowStorage};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use sqlx::PgPool;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// A file to upload when the next delete reaches the bucket
#[derive(Debug)]
struct Upload {
    pool: PgPool,
    workflow_id: Uuid,
    activity_key: &'static str,
    filename: &'static str,
}

/// An object store in memory that can refuse deletes, and can have a file
/// uploaded just before a delete is carried out
#[derive(Debug)]
struct Bucket {
    objects: Arc<InMemory>,
    refuses_deletes: AtomicBool,
    uploads_on_delete: Mutex<Option<Upload>>,
}

impl Bucket {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            objects: Arc::new(InMemory::new()),
            refuses_deletes: AtomicBool::new(false),
            uploads_on_delete: Mutex::new(None),
        })
    }

    async fn object_count(&self) -> usize {
        self.objects.list(None).count().await
    }
}

impl std::fmt::Display for Bucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bucket")
    }
}

#[async_trait]
impl ObjectStore for Bucket {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.objects.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.objects.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.objects.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        if self.refuses_deletes.load(Ordering::SeqCst) {
            return locations
                .map(|_| {
                    Err(object_store::Error::Generic {
                        store: "test",
                        source: "the bucket refuses deletes".into(),
                    })
                })
                .boxed();
        }

        let upload = self.uploads_on_delete.lock().unwrap().take();
        let objects = Arc::clone(&self.objects);
        match upload {
            None => objects.delete_stream(locations),
            Some(upload) => stream::once(async move {
                let store = Arc::clone(&objects) as Arc<dyn ObjectStore>;
                S3Storage::with_store(upload.pool, store, None)
                    .expect("storage")
                    .upload_file(
                        upload.workflow_id,
                        upload.activity_key,
                        upload.filename,
                        None,
                        content(b"uploaded while the delete was under way"),
                    )
                    .await
                    .expect("upload during the delete");
                objects.delete_stream(locations)
            })
            .flatten()
            .boxed(),
        }
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.objects.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.objects.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.objects.copy_opts(from, to, options).await
    }
}

fn content(
    bytes: &'static [u8],
) -> Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send + Unpin>> {
    Box::pin(stream::iter(vec![Ok(Bytes::from_static(bytes))]))
}

fn s3_storage(pool: &PgPool) -> (S3Storage, Arc<Bucket>) {
    let bucket = Bucket::new();
    let store = Arc::clone(&bucket) as Arc<dyn ObjectStore>;
    let storage = S3Storage::with_store(pool.clone(), store, Some("files")).expect("storage");
    (storage, bucket)
}

async fn upload(storage: &dyn WorkflowStorage, workflow_id: Uuid, activity_key: &str, name: &str) {
    storage
        .upload_file(workflow_id, activity_key, name, None, content(b"content"))
        .await
        .expect("upload");
}

async fn read(
    storage: &dyn WorkflowStorage,
    workflow_id: Uuid,
    activity_key: &str,
    name: &str,
) -> Vec<u8> {
    let mut chunks = storage
        .download_file(workflow_id, activity_key, name)
        .await
        .expect("download");
    let mut bytes = Vec::new();
    while let Some(chunk) = chunks.next().await {
        bytes.extend_from_slice(&chunk.expect("chunk"));
    }
    bytes
}

async fn row_count(pool: &PgPool, workflow_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM workflow_files WHERE workflow_id = $1")
        .bind(workflow_id)
        .fetch_one(pool)
        .await
        .expect("row count")
}

async fn large_object_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM pg_largeobject_metadata")
        .fetch_one(pool)
        .await
        .expect("large object count")
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_a_file_removes_its_object_and_its_row(pool: PgPool) {
    let (storage, bucket) = s3_storage(&pool);
    let workflow_id = Uuid::now_v7();
    upload(&storage, workflow_id, "a", "one.txt").await;
    upload(&storage, workflow_id, "a", "two.txt").await;
    assert_eq!(bucket.object_count().await, 2);

    let deleted = storage
        .delete_file(workflow_id, "a", "one.txt")
        .await
        .expect("delete");

    assert!(deleted);
    assert_eq!(bucket.object_count().await, 1);
    assert!(matches!(
        storage.get_file_metadata(workflow_id, "a", "one.txt").await,
        Err(StorageError::FileNotFound(_))
    ));
    // The other file of the activity is untouched
    assert_eq!(
        read(&storage, workflow_id, "a", "two.txt").await,
        b"content"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_a_file_that_is_not_there_says_so(pool: PgPool) {
    let (storage, _bucket) = s3_storage(&pool);
    let workflow_id = Uuid::now_v7();
    upload(&storage, workflow_id, "a", "one.txt").await;

    assert!(
        storage
            .delete_file(workflow_id, "a", "one.txt")
            .await
            .expect("delete")
    );
    // Asked for again, and for a file that never was
    assert!(
        !storage
            .delete_file(workflow_id, "a", "one.txt")
            .await
            .expect("delete again")
    );
    assert!(
        !storage
            .delete_file(workflow_id, "a", "never.txt")
            .await
            .expect("delete")
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_a_workflows_files_removes_every_object_and_says_how_many(pool: PgPool) {
    let (storage, bucket) = s3_storage(&pool);
    let workflow_id = Uuid::now_v7();
    let other_workflow = Uuid::now_v7();
    upload(&storage, workflow_id, "a", "one.txt").await;
    upload(&storage, workflow_id, "a", "two.txt").await;
    upload(&storage, workflow_id, "b", "three.txt").await;
    upload(&storage, other_workflow, "a", "keep.txt").await;

    let deleted = storage
        .delete_workflow_files(workflow_id)
        .await
        .expect("delete");

    assert_eq!(deleted, 3);
    assert_eq!(row_count(&pool, workflow_id).await, 0);
    // Another workflow's file is untouched, row and object
    assert_eq!(bucket.object_count().await, 1);
    assert_eq!(
        read(&storage, other_workflow, "a", "keep.txt").await,
        b"content"
    );
    // Asked for again
    assert_eq!(
        storage
            .delete_workflow_files(workflow_id)
            .await
            .expect("delete again"),
        0
    );
}

/// #64: the row used to be removed first, so a refused delete left an object
/// that nothing named and no request could remove.
#[sqlx::test(migrations = "../migrations")]
async fn a_refused_delete_leaves_the_file_listed_and_can_be_asked_for_again(pool: PgPool) {
    let (storage, bucket) = s3_storage(&pool);
    let workflow_id = Uuid::now_v7();
    upload(&storage, workflow_id, "a", "one.txt").await;

    bucket.refuses_deletes.store(true, Ordering::SeqCst);
    let refused = storage.delete_file(workflow_id, "a", "one.txt").await;

    assert!(refused.is_err(), "the object store's refusal is reported");
    assert_eq!(row_count(&pool, workflow_id).await, 1);
    assert_eq!(
        read(&storage, workflow_id, "a", "one.txt").await,
        b"content"
    );

    bucket.refuses_deletes.store(false, Ordering::SeqCst);
    assert!(
        storage
            .delete_file(workflow_id, "a", "one.txt")
            .await
            .expect("delete again")
    );
    assert_eq!(row_count(&pool, workflow_id).await, 0);
    assert_eq!(bucket.object_count().await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn a_refused_delete_of_a_workflows_files_leaves_them_listed(pool: PgPool) {
    let (storage, bucket) = s3_storage(&pool);
    let workflow_id = Uuid::now_v7();
    upload(&storage, workflow_id, "a", "one.txt").await;
    upload(&storage, workflow_id, "b", "two.txt").await;

    bucket.refuses_deletes.store(true, Ordering::SeqCst);
    let refused = storage.delete_workflow_files(workflow_id).await;

    assert!(refused.is_err(), "the object store's refusal is reported");
    assert_eq!(row_count(&pool, workflow_id).await, 2);
    assert_eq!(bucket.object_count().await, 2);

    bucket.refuses_deletes.store(false, Ordering::SeqCst);
    assert_eq!(
        storage
            .delete_workflow_files(workflow_id)
            .await
            .expect("delete again"),
        2
    );
    assert_eq!(row_count(&pool, workflow_id).await, 0);
    assert_eq!(bucket.object_count().await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn files_the_postgresql_provider_wrote_are_deleted_with_their_large_objects(pool: PgPool) {
    let postgresql = PostgresStorage::new(pool.clone());
    let (storage, bucket) = s3_storage(&pool);
    let workflow_id = Uuid::now_v7();
    upload(&postgresql, workflow_id, "a", "large-object.txt").await;
    upload(&postgresql, workflow_id, "a", "another.txt").await;
    upload(&storage, workflow_id, "b", "object.txt").await;
    assert_eq!(large_object_count(&pool).await, 2);

    assert!(
        storage
            .delete_file(workflow_id, "a", "large-object.txt")
            .await
            .expect("delete")
    );
    assert_eq!(large_object_count(&pool).await, 1);

    // One of each kind is left
    assert_eq!(
        storage
            .delete_workflow_files(workflow_id)
            .await
            .expect("delete"),
        2
    );
    assert_eq!(large_object_count(&pool).await, 0);
    assert_eq!(bucket.object_count().await, 0);
    assert_eq!(row_count(&pool, workflow_id).await, 0);
}

/// The object is deleted before the row, with no transaction open, so a file
/// can be uploaded again in between. The row then removed names the new
/// object, which has to go too.
#[sqlx::test(migrations = "../migrations")]
async fn a_file_uploaded_again_during_its_delete_is_deleted_too(pool: PgPool) {
    let (storage, bucket) = s3_storage(&pool);
    let workflow_id = Uuid::now_v7();
    upload(&storage, workflow_id, "a", "one.txt").await;
    *bucket.uploads_on_delete.lock().unwrap() = Some(Upload {
        pool: pool.clone(),
        workflow_id,
        activity_key: "a",
        filename: "one.txt",
    });

    let deleted = storage
        .delete_file(workflow_id, "a", "one.txt")
        .await
        .expect("delete");

    assert!(deleted);
    assert!(
        bucket.uploads_on_delete.lock().unwrap().is_none(),
        "the upload happened"
    );
    assert_eq!(row_count(&pool, workflow_id).await, 0);
    assert_eq!(
        bucket.object_count().await,
        0,
        "no object is left without a row"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn a_file_uploaded_during_the_delete_of_a_workflows_files_is_deleted_too(pool: PgPool) {
    let (storage, bucket) = s3_storage(&pool);
    let workflow_id = Uuid::now_v7();
    upload(&storage, workflow_id, "a", "one.txt").await;
    *bucket.uploads_on_delete.lock().unwrap() = Some(Upload {
        pool: pool.clone(),
        workflow_id,
        activity_key: "b",
        filename: "late.txt",
    });

    let deleted = storage
        .delete_workflow_files(workflow_id)
        .await
        .expect("delete");

    assert_eq!(
        deleted, 2,
        "the file that was there and the one uploaded meanwhile"
    );
    assert_eq!(row_count(&pool, workflow_id).await, 0);
    assert_eq!(
        bucket.object_count().await,
        0,
        "no object is left without a row"
    );
}
