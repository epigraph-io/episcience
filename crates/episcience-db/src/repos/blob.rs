use epigraph_db::Viewer;
use episcience_core::{BlobRef, BlobStorage, HashAlgorithm, Ownership, VerifyStatus, Visibility};
use sqlx::Row;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::errors::DbError;

pub struct BlobRepository;

/// Every column of a blob row, as `row_to_blob` reads it, on alias `b`.
const BLOB_COLS: &str = "b.id, b.filename, b.mime_type, b.size_bytes, b.content_hash,
    b.uploader_id, b.sample_id, b.labels, b.properties, b.created_at,
    b.owner_group_id, b.visibility, b.storage, b.location_uri, b.hash_algorithm,
    b.is_manifest, b.verify_status, b.last_verified_at, b.last_verified_by,
    b.last_observed_hash";

/// An external blob to register (migration 5043): bytes that stay at
/// `location_uri`, described by the caller. `content_hash` is DECLARED, not
/// computed: it is what a later verification compares against, and it never
/// names a file in the local blob directory.
pub struct NewExternalBlob<'a> {
    pub filename: &'a str,
    pub mime_type: &'a str,
    pub size_bytes: i64,
    pub content_hash: &'a [u8],
    pub hash_algorithm: HashAlgorithm,
    pub location_uri: &'a str,
    pub is_manifest: bool,
    pub uploader_id: Uuid,
    pub sample_id: Option<Uuid>,
    pub labels: &'a [String],
    pub properties: &'a serde_json::Value,
}

/// What a verifier with access to an external blob's store observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyObservation {
    /// The bytes at the location hash (with the blob's algorithm) to this.
    Hashed(Vec<u8>),
    /// The verifier could not read the bytes.
    Unreachable,
}

impl BlobRepository {
    /// Store blob from bytes already in memory (the MCP base64 path): the
    /// same staging and placement as a streamed upload
    /// ([`Self::stager`] then [`Self::store_staged`]), with no size cap of its
    /// own (the caller enforces it on the decoded payload).
    #[allow(clippy::too_many_arguments)]
    pub async fn store(
        conn: &mut sqlx::PgConnection,
        blob_dir: &Path,
        filename: &str,
        mime_type: &str,
        content: &[u8],
        uploader_id: Uuid,
        sample_id: Option<Uuid>,
        labels: &[String],
        properties: &serde_json::Value,
        owner: Ownership,
    ) -> Result<BlobRef, DbError> {
        let mut stager = Self::stager(blob_dir, usize::MAX)
            .await
            .map_err(DbError::from)?;
        stager.push(content).await.map_err(DbError::from)?;
        let staged = stager.finish().await.map_err(DbError::from)?;
        Self::store_staged(
            conn,
            blob_dir,
            staged,
            filename,
            mime_type,
            uploader_id,
            sample_id,
            labels,
            properties,
            owner,
        )
        .await
    }

    /// Start staging an upload of at most `max_bytes`: a private temp file
    /// inside `blob_dir` (same filesystem, so the final rename is atomic),
    /// hashed with BLAKE3 as it is written.
    pub async fn stager(blob_dir: &Path, max_bytes: usize) -> Result<BlobStager, BlobStageError> {
        tokio::fs::create_dir_all(blob_dir)
            .await
            .map_err(|e| BlobStageError::Io(format!("create blob dir: {e}")))?;
        let tmp_path = blob_dir.join(format!(".upload-{}.part", Uuid::now_v7()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .await
            .map_err(|e| BlobStageError::Io(format!("create staging file: {e}")))?;
        Ok(BlobStager {
            file,
            guard: TempGuard(Some(tmp_path)),
            blob_dir: blob_dir.to_path_buf(),
            hasher: blake3::Hasher::new(),
            size: 0,
            max_bytes,
        })
    }

    /// Record a staged upload: insert the metadata row, move the staging
    /// file to its content-addressed path, then release a savepoint. Callers
    /// run this inside their own `write_as` transaction, so the row becomes
    /// durable only when the CALLER commits; the file is placed before that,
    /// so a rollback or commit failure leaves at worst an unreferenced
    /// content-addressed file (harmless: the next upload of the same bytes
    /// reuses it). Content-addressed: if the hash's file already exists and
    /// still has that hash, it is not re-written (dedup), and the staging file
    /// is removed on drop; a damaged one is replaced by the upload. Each
    /// upload stages under its own `create_new` name, so a leftover or
    /// concurrent upload of the same content can never have a partial file
    /// renamed into place.
    #[allow(clippy::too_many_arguments)]
    pub async fn store_staged(
        conn: &mut sqlx::PgConnection,
        blob_dir: &Path,
        mut staged: StagedBlob,
        filename: &str,
        mime_type: &str,
        uploader_id: Uuid,
        sample_id: Option<Uuid>,
        labels: &[String],
        properties: &serde_json::Value,
        owner: Ownership,
    ) -> Result<BlobRef, DbError> {
        let id = Uuid::now_v7();
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        // On any early return below, `staged` drops and removes its temp file.
        let row = sqlx::query(&format!(
            r#"
            INSERT INTO blobs AS b (id, filename, mime_type, size_bytes, content_hash,
                uploader_id, sample_id, labels, properties, created_at,
                owner_group_id, visibility)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), $10, $11)
            RETURNING {BLOB_COLS}
            "#
        ))
        .bind(id)
        .bind(filename)
        .bind(mime_type)
        .bind(staged.size_bytes)
        .bind(&staged.content_hash[..])
        .bind(uploader_id)
        .bind(sample_id)
        .bind(labels)
        .bind(properties)
        .bind(owner.owner_group_id)
        .bind(owner.visibility.as_str())
        .fetch_one(&mut *tx)
        .await?;

        place_staged(blob_dir, &mut staged).await?;
        tx.commit().await?;
        Ok(row_to_blob(&row))
    }

    /// Record a staged upload under an id chosen BEFORE the upload (the
    /// out-of-band upload token carries it), idempotently: when a row with
    /// `id` already exists, nothing is inserted and that row is returned,
    /// provided the viewer may write it and it is the same upload (same
    /// uploader, sample and content hash); otherwise `Constraint`. A replay of
    /// one token therefore yields one blob. Placement and transaction shape
    /// are as for [`Self::store_staged`], which stays a plain INSERT for every
    /// other path.
    #[allow(clippy::too_many_arguments)]
    pub async fn store_staged_with_id(
        conn: &mut sqlx::PgConnection,
        blob_dir: &Path,
        mut staged: StagedBlob,
        id: Uuid,
        viewer: &Viewer,
        filename: &str,
        mime_type: &str,
        uploader_id: Uuid,
        sample_id: Option<Uuid>,
        labels: &[String],
        properties: &serde_json::Value,
        owner: Ownership,
    ) -> Result<BlobRef, DbError> {
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        let inserted = sqlx::query(&format!(
            r#"
            INSERT INTO blobs AS b (id, filename, mime_type, size_bytes, content_hash,
                uploader_id, sample_id, labels, properties, created_at,
                owner_group_id, visibility)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), $10, $11)
            ON CONFLICT (id) DO NOTHING
            RETURNING {BLOB_COLS}
            "#
        ))
        .bind(id)
        .bind(filename)
        .bind(mime_type)
        .bind(staged.size_bytes)
        .bind(&staged.content_hash[..])
        .bind(uploader_id)
        .bind(sample_id)
        .bind(labels)
        .bind(properties)
        .bind(owner.owner_group_id)
        .bind(owner.visibility.as_str())
        .fetch_optional(&mut *tx)
        .await?;

        // On any early return below, `staged` drops and removes its temp file.
        let blob = match inserted {
            Some(row) => row_to_blob(&row),
            None => {
                let existing = Self::get_writable(&mut *tx, id, viewer).await?;
                if existing.uploader_id != uploader_id
                    || existing.sample_id != sample_id
                    || existing.content_hash[..] != staged.content_hash[..]
                {
                    return Err(DbError::Constraint(format!(
                        "blob {id} already exists as a different upload"
                    )));
                }
                existing
            }
        };
        place_staged(blob_dir, &mut staged).await?;
        tx.commit().await?;
        Ok(blob)
    }

    /// Open a stored blob's file for reading, with its length on disk. The
    /// open file keeps naming the same bytes when an upload replaces the
    /// stored file meanwhile (replacement is a rename).
    pub async fn open_content(
        blob_dir: &Path,
        content_hash: &[u8],
    ) -> Result<(tokio::fs::File, u64), DbError> {
        let path = content_path(blob_dir, content_hash)?;
        let opened = async {
            let file = tokio::fs::File::open(&path).await?;
            let len = file.metadata().await?.len();
            Ok((file, len))
        };
        opened
            .await
            .map_err(|e| content_error(&path, content_hash, e))
    }

    /// Read blob content from filesystem, whole.
    pub async fn read_content(blob_dir: &Path, content_hash: &[u8]) -> Result<Vec<u8>, DbError> {
        let path = content_path(blob_dir, content_hash)?;
        tokio::fs::read(&path)
            .await
            .map_err(|e| content_error(&path, content_hash, e))
    }

    /// Blob metadata by ID, UNFILTERED (internal use; request handlers use
    /// [`Self::get_readable`]).
    pub async fn get_by_id<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
    ) -> Result<BlobRef, DbError> {
        let row = sqlx::query(&format!("SELECT {BLOB_COLS} FROM blobs b WHERE b.id = $1"))
            .bind(id)
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| DbError::NotFound {
                entity: "blob".into(),
                id: id.to_string(),
            })?;

        Ok(row_to_blob(&row))
    }

    /// Blob metadata if `viewer` can read it; an invisible blob is reported
    /// exactly like a missing one.
    pub async fn get_readable<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        viewer: &Viewer,
    ) -> Result<BlobRef, DbError> {
        let sql = viewer.splice(
            &format!("SELECT {BLOB_COLS} FROM blobs b WHERE b.id = $1 /* {{VISIBILITY:b}} */"),
            2,
        );
        let mut q = sqlx::query(&sql).bind(id);
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        let row = q
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| DbError::NotFound {
                entity: "blob".into(),
                id: id.to_string(),
            })?;
        Ok(row_to_blob(&row))
    }

    /// The blobs of a sample that `viewer` can read.
    pub async fn list_by_sample<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        sample_id: Uuid,
        viewer: &Viewer,
    ) -> Result<Vec<BlobRef>, DbError> {
        let sql = viewer.splice(
            &format!(
                "SELECT {BLOB_COLS} FROM blobs b WHERE b.sample_id = $1 /* {{VISIBILITY:b}} */
                  ORDER BY b.created_at DESC"
            ),
            2,
        );
        let mut q = sqlx::query(&sql).bind(sample_id);
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        let rows = q.fetch_all(executor).await?;
        Ok(rows.iter().map(row_to_blob).collect())
    }

    /// Register an external blob: a metadata row only, no bytes written
    /// anywhere. The row's tenancy pair is `owner` (the sample's pair when
    /// attached, as for an upload).
    pub async fn register_external<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        new: &NewExternalBlob<'_>,
        owner: Ownership,
    ) -> Result<BlobRef, DbError> {
        let row = sqlx::query(&format!(
            "INSERT INTO blobs AS b (id, filename, mime_type, size_bytes, content_hash,
                 uploader_id, sample_id, labels, properties, created_at,
                 owner_group_id, visibility, storage, location_uri, hash_algorithm, is_manifest)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now(), $10, $11,
                     'external', $12, $13, $14)
             RETURNING {BLOB_COLS}"
        ))
        .bind(Uuid::now_v7())
        .bind(new.filename)
        .bind(new.mime_type)
        .bind(new.size_bytes)
        .bind(new.content_hash)
        .bind(new.uploader_id)
        .bind(new.sample_id)
        .bind(new.labels)
        .bind(new.properties)
        .bind(owner.owner_group_id)
        .bind(owner.visibility.as_str())
        .bind(new.location_uri)
        .bind(new.hash_algorithm.as_str())
        .bind(new.is_manifest)
        .fetch_one(executor)
        .await?;
        Ok(row_to_blob(&row))
    }

    /// Blob metadata if `viewer` can WRITE it (its owner group is one the
    /// viewer may write); a blob the viewer cannot write is reported exactly
    /// like a missing one.
    pub async fn get_writable<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        viewer: &Viewer,
    ) -> Result<BlobRef, DbError> {
        let sql = viewer.splice_write(
            &format!("SELECT {BLOB_COLS} FROM blobs b WHERE b.id = $1 /* {{WRITABLE:b}} */"),
            2,
        );
        let mut q = sqlx::query(&sql).bind(id);
        if let Some(groups) = viewer.writable_bind() {
            q = q.bind(groups);
        }
        let row = q
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| DbError::NotFound {
                entity: "blob".into(),
                id: id.to_string(),
            })?;
        Ok(row_to_blob(&row))
    }

    /// Record an in-place verification of an EXTERNAL blob the viewer may
    /// write. The status is computed here, in the same statement, from the
    /// row's own `content_hash`: `ok` when the observed hash equals it,
    /// `mismatch` otherwise (the observed hash is kept), `unreachable` when the
    /// verifier could not read the bytes. A local blob, or one the viewer
    /// cannot write, is not found (local blobs are verified by the server
    /// itself, from the blob directory).
    pub async fn record_verification<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        viewer: &Viewer,
        observation: &VerifyObservation,
        verifier: Uuid,
    ) -> Result<BlobRef, DbError> {
        let observed: Option<&[u8]> = match observation {
            VerifyObservation::Hashed(h) => {
                if h.len() != 32 {
                    return Err(DbError::Constraint(format!(
                        "observed hash must be 32 bytes, got {}",
                        h.len()
                    )));
                }
                Some(h)
            }
            VerifyObservation::Unreachable => None,
        };
        let sql = viewer.splice_write(
            &format!(
                "UPDATE blobs AS b
                    SET verify_status = CASE WHEN $2::bytea IS NULL THEN 'unreachable'
                                             WHEN $2::bytea = b.content_hash THEN 'ok'
                                             ELSE 'mismatch' END,
                        last_observed_hash = $2::bytea,
                        last_verified_at = now(),
                        last_verified_by = $3
                  WHERE b.id = $1 AND b.storage = 'external' /* {{WRITABLE:b}} */
              RETURNING {BLOB_COLS}"
            ),
            4,
        );
        let mut q = sqlx::query(&sql).bind(id).bind(observed).bind(verifier);
        if let Some(groups) = viewer.writable_bind() {
            q = q.bind(groups);
        }
        let row = q
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| DbError::NotFound {
                entity: "external blob".into(),
                id: id.to_string(),
            })?;
        Ok(row_to_blob(&row))
    }

    /// Verify blob integrity: re-hash the file (in chunks, never held whole)
    /// and compare to stored hash.
    pub async fn verify_integrity(blob_dir: &Path, stored_hash: &[u8]) -> Result<bool, DbError> {
        let path = content_path(blob_dir, stored_hash)?;
        let (actual, _) = hash_file(&path)
            .await
            .map_err(|e| content_error(&path, stored_hash, e))?;
        Ok(actual[..] == stored_hash[..])
    }
}

fn row_to_blob(row: &sqlx::postgres::PgRow) -> BlobRef {
    BlobRef {
        id: row.get("id"),
        filename: row.get("filename"),
        mime_type: row.get("mime_type"),
        size_bytes: row.get("size_bytes"),
        content_hash: row.get("content_hash"),
        uploader_id: row.get("uploader_id"),
        sample_id: row.get("sample_id"),
        labels: row.get("labels"),
        properties: row.get("properties"),
        created_at: row.get("created_at"),
        owner_group_id: row
            .try_get::<Option<Uuid>, _>("owner_group_id")
            .ok()
            .flatten(),
        visibility: row
            .try_get::<Option<String>, _>("visibility")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<Visibility>().ok()),
        // An unreadable storage kind reads as EXTERNAL (never local): a local
        // blob is read from the blob directory by its hash, which must only
        // happen for a hash the server computed.
        storage: row
            .get::<String, _>("storage")
            .parse::<BlobStorage>()
            .unwrap_or(BlobStorage::External),
        location_uri: row.get("location_uri"),
        hash_algorithm: row
            .get::<String, _>("hash_algorithm")
            .parse::<HashAlgorithm>()
            .unwrap_or_default(),
        is_manifest: row.get("is_manifest"),
        verify_status: row
            .get::<Option<String>, _>("verify_status")
            .and_then(|v| v.parse::<VerifyStatus>().ok()),
        last_verified_at: row.get("last_verified_at"),
        last_verified_by: row.get("last_verified_by"),
        last_observed_hash: row.get("last_observed_hash"),
    }
}

/// The content-addressed path of a local blob.
fn content_path(blob_dir: &Path, content_hash: &[u8]) -> Result<PathBuf, DbError> {
    if content_hash.len() < 4 {
        return Err(DbError::Constraint(format!(
            "content_hash too short: {} bytes",
            content_hash.len()
        )));
    }
    let hex = hex::encode(content_hash);
    Ok(blob_dir
        .join(&hex[0..2])
        .join(&hex[2..4])
        .join(format!("{hex}.blob")))
}

/// A failed read of a stored file: `NotFound` when it is absent.
fn content_error(path: &Path, content_hash: &[u8], e: std::io::Error) -> DbError {
    if e.kind() == std::io::ErrorKind::NotFound {
        DbError::NotFound {
            entity: "blob_file".into(),
            id: hex::encode(content_hash),
        }
    } else {
        tracing::warn!(path = %path.display(), error = %e, "blob read failed");
        DbError::Io(e.to_string())
    }
}

/// BLAKE3 of a file, read in chunks on the blocking pool, and the file's stamp
/// from before the read.
async fn hash_file(path: &Path) -> std::io::Result<([u8; 32], FileStamp)> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path)?;
        let stamp = FileStamp::of(&file.metadata()?);
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(file)?;
        Ok((hasher.finalize().into(), stamp))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Which file is at a path and when it last changed: equal stamps mean the
/// same file, not written to in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    fn of(m: &std::fs::Metadata) -> Self {
        FileStamp {
            device: m.dev(),
            inode: m.ino(),
            len: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

/// The stamp of the file stored under `content_hash` when it still has that
/// hash; `None` when there is none, or it is damaged or cannot be read.
async fn intact_stored_file(blob_dir: &Path, content_hash: &[u8; 32]) -> Option<FileStamp> {
    let path = content_path(blob_dir, content_hash).ok()?;
    match hash_file(&path).await {
        Ok((stored, stamp)) if stored == *content_hash => Some(stamp),
        Ok(_) => {
            tracing::warn!(path = %path.display(), "stored blob is damaged; an upload of it replaces it");
            None
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "stored blob is unreadable; an upload of it replaces it");
            None
        }
    }
}

/// Move a staged upload to its content-addressed path, unless the file there is
/// the one [`BlobStager::finish`] found intact, unchanged since (dedup; the
/// staging file is then removed on drop). Any other file there is replaced
/// without reading it: the staged bytes were hashed as they arrived, and the
/// rename is atomic, so a reader sees the old file or the whole new one.
async fn place_staged(blob_dir: &Path, staged: &mut StagedBlob) -> Result<(), DbError> {
    let file_path = content_path(blob_dir, &staged.content_hash)?;
    let dir = file_path.parent().expect("a content path has a parent");
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| DbError::Io(format!("Failed to create blob dir: {e}")))?;
    let stored = tokio::fs::metadata(&file_path)
        .await
        .ok()
        .map(|m| FileStamp::of(&m));
    if stored.is_none() || stored != staged.intact {
        let tmp = staged.guard.path().to_path_buf();
        tokio::fs::rename(&tmp, &file_path)
            .await
            .map_err(|e| DbError::Io(format!("blob rename failed: {e}")))?;
        staged.guard.disarm();
    }
    sync_dirs(blob_dir, dir).await
}

/// Flush the directory entries that name a stored file, up to `blob_dir`, so
/// that a committed upload keeps its file across a power loss. Also for a file
/// that was already there: the upload that placed it may not have got here yet.
async fn sync_dirs(blob_dir: &Path, dir: &Path) -> Result<(), DbError> {
    for d in dir.ancestors().take(3) {
        let synced = async { tokio::fs::File::open(d).await?.sync_all().await };
        synced
            .await
            .map_err(|e| DbError::Io(format!("blob directory sync failed: {e}")))?;
        if d == blob_dir {
            break;
        }
    }
    Ok(())
}

/// Why staging an upload stopped.
#[derive(Debug, thiserror::Error)]
pub enum BlobStageError {
    /// The upload passed its cap; staging stopped at the chunk that crossed
    /// it, without reading the rest.
    #[error("file too large: more than {max} bytes")]
    TooLarge { max: usize },
    /// The uploader declared a content hash the received bytes do not have.
    #[error("content hash mismatch: declared {declared}, received {actual}")]
    HashMismatch { declared: String, actual: String },
    #[error("blob staging I/O: {0}")]
    Io(String),
}

impl From<BlobStageError> for DbError {
    fn from(e: BlobStageError) -> Self {
        match e {
            BlobStageError::Io(m) => DbError::Io(m),
            other => DbError::Constraint(other.to_string()),
        }
    }
}

/// Removes a staging file on drop unless disarmed (it was renamed into place).
#[derive(Debug)]
struct TempGuard(Option<PathBuf>);

impl TempGuard {
    fn path(&self) -> &Path {
        self.0.as_deref().expect("staging guard already disarmed")
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// An upload being written, chunk by chunk, to its staging file. Dropping it
/// (on any error) removes the file.
#[derive(Debug)]
pub struct BlobStager {
    file: tokio::fs::File,
    guard: TempGuard,
    blob_dir: PathBuf,
    hasher: blake3::Hasher,
    size: usize,
    max_bytes: usize,
}

impl BlobStager {
    /// Append one chunk. Refuses, before writing it, the chunk that would
    /// take the upload past its cap, so an oversized upload is never read
    /// (or held) in full.
    pub async fn push(&mut self, chunk: &[u8]) -> Result<(), BlobStageError> {
        if chunk.len() > self.max_bytes - self.size {
            return Err(BlobStageError::TooLarge {
                max: self.max_bytes,
            });
        }
        self.file
            .write_all(chunk)
            .await
            .map_err(|e| BlobStageError::Io(format!("blob write failed: {e}")))?;
        self.hasher.update(chunk);
        self.size += chunk.len();
        Ok(())
    }

    /// Bytes accepted so far.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Flush the staging file and seal the hash. A file already stored under
    /// that hash is read and hashed here, before the caller opens the
    /// transaction that records the upload: the insert locks the sample.
    pub async fn finish(mut self) -> Result<StagedBlob, BlobStageError> {
        self.file
            .flush()
            .await
            .map_err(|e| BlobStageError::Io(format!("blob flush failed: {e}")))?;
        self.file
            .sync_all()
            .await
            .map_err(|e| BlobStageError::Io(format!("blob sync failed: {e}")))?;
        let content_hash: [u8; 32] = self.hasher.finalize().into();
        let intact = intact_stored_file(&self.blob_dir, &content_hash).await;
        let guard = TempGuard(self.guard.0.take());
        Ok(StagedBlob {
            guard,
            content_hash,
            intact,
            size_bytes: self.size as i64,
        })
    }
}

/// A fully received upload, in its staging file, not yet recorded.
/// Dropping it removes the staging file.
#[derive(Debug)]
pub struct StagedBlob {
    guard: TempGuard,
    content_hash: [u8; 32],
    /// The file found stored under this hash, when it had the hash.
    intact: Option<FileStamp>,
    size_bytes: i64,
}

impl StagedBlob {
    /// BLAKE3 of the received bytes (the same digest as
    /// `ContentHasher::hash` over them).
    pub fn content_hash(&self) -> &[u8; 32] {
        &self.content_hash
    }

    pub fn size_bytes(&self) -> i64 {
        self.size_bytes
    }

    /// The staging file (tests and diagnostics).
    pub fn staging_path(&self) -> &Path {
        self.guard.path()
    }

    /// Refuse the upload when the uploader declared a different hash.
    pub fn check_declared(&self, declared: &[u8]) -> Result<(), BlobStageError> {
        if declared == self.content_hash {
            Ok(())
        } else {
            Err(BlobStageError::HashMismatch {
                declared: hex::encode(declared),
                actual: hex::encode(self.content_hash),
            })
        }
    }
}

#[cfg(test)]
mod stage_tests {
    use super::*;
    use epigraph_crypto::ContentHasher;

    fn entries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    // The digest of a streamed upload is the one every other blob path
    // (dedup, verify_integrity) computes over the same bytes.
    #[tokio::test]
    async fn chunked_hash_equals_content_hasher_over_the_whole() {
        let dir = tempfile::TempDir::new().unwrap();
        let data: Vec<u8> = (0..200_003u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut s = BlobRepository::stager(dir.path(), data.len())
            .await
            .unwrap();
        for c in data.chunks(7_919) {
            s.push(c).await.unwrap();
        }
        let staged = s.finish().await.unwrap();
        assert_eq!(staged.content_hash(), &ContentHasher::hash(&data));
        assert_eq!(staged.size_bytes(), data.len() as i64);
        assert_eq!(std::fs::read(staged.staging_path()).unwrap(), data);
    }

    // The cap is enforced on the chunk that crosses it (not after the whole
    // upload arrived), exactly at the boundary, and the staging file is gone.
    #[tokio::test]
    async fn cap_refuses_the_crossing_chunk_and_removes_the_staging_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut s = BlobRepository::stager(dir.path(), 10).await.unwrap();
        s.push(b"12345").await.unwrap();
        s.push(b"67890").await.unwrap(); // exactly at the cap: accepted
        let err = s.push(b"x").await.unwrap_err();
        assert!(
            matches!(err, BlobStageError::TooLarge { max: 10 }),
            "{err:?}"
        );
        assert_eq!(s.size(), 10, "the refused chunk must not be counted");
        drop(s);
        assert!(entries(dir.path()).is_empty(), "{:?}", entries(dir.path()));
    }

    #[tokio::test]
    async fn declared_hash_mismatch_is_refused_and_leaves_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut s = BlobRepository::stager(dir.path(), 64).await.unwrap();
        s.push(b"payload").await.unwrap();
        let staged = s.finish().await.unwrap();
        staged
            .check_declared(&ContentHasher::hash(b"payload"))
            .expect("the true hash is accepted");
        let err = staged
            .check_declared(&ContentHasher::hash(b"other"))
            .unwrap_err();
        assert!(
            matches!(err, BlobStageError::HashMismatch { .. }),
            "{err:?}"
        );
        drop(staged);
        assert!(entries(dir.path()).is_empty(), "{:?}", entries(dir.path()));
    }

    async fn staged(dir: &Path, data: &[u8]) -> StagedBlob {
        let mut s = BlobRepository::stager(dir, data.len()).await.unwrap();
        s.push(data).await.unwrap();
        s.finish().await.unwrap()
    }

    // A stored file that no longer has its hash (cut short, or altered at the
    // same length) is replaced by the next upload of the same bytes.
    #[tokio::test]
    async fn placing_an_upload_replaces_a_damaged_stored_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let data = b"the bytes of the upload";
        let hash = ContentHasher::hash(data);
        let path = content_path(dir.path(), &hash).unwrap();
        for damaged in [&data[..7], &b"The bytes of the upload"[..], &b""[..]] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, damaged).unwrap();
            assert!(!BlobRepository::verify_integrity(dir.path(), &hash)
                .await
                .unwrap());
            let mut s = staged(dir.path(), data).await;
            place_staged(dir.path(), &mut s).await.unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), data);
            assert!(BlobRepository::verify_integrity(dir.path(), &hash)
                .await
                .unwrap());
        }
    }

    // An intact stored file is kept (same inode), and the staging file of the
    // duplicate upload is removed.
    #[tokio::test]
    async fn placing_an_upload_keeps_an_intact_stored_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = content_path(dir.path(), &ContentHasher::hash(b"same")).unwrap();
        let mut first = staged(dir.path(), b"same").await;
        place_staged(dir.path(), &mut first).await.unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        let mut again = staged(dir.path(), b"same").await;
        let staging = again.staging_path().to_path_buf();
        place_staged(dir.path(), &mut again).await.unwrap();
        drop(again);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert!(!staging.exists());
    }

    // The stored file is hashed when the upload is staged. One that is damaged,
    // removed or replaced between that and the placement is not kept.
    #[tokio::test]
    async fn placing_an_upload_replaces_a_file_changed_since_it_was_hashed() {
        let dir = tempfile::TempDir::new().unwrap();
        let data = b"the bytes of the upload";
        let path = content_path(dir.path(), &ContentHasher::hash(data)).unwrap();
        let mut first = staged(dir.path(), data).await;
        place_staged(dir.path(), &mut first).await.unwrap();
        for change in ["overwrite", "truncate", "remove", "replace"] {
            let mut s = staged(dir.path(), data).await;
            assert!(s.intact.is_some(), "{change}: the stored file was intact");
            // Past the granularity of file times.
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            match change {
                "overwrite" => std::fs::write(&path, b"The bytes of the upload").unwrap(),
                "truncate" => std::fs::write(&path, b"the").unwrap(),
                "remove" => std::fs::remove_file(&path).unwrap(),
                _ => {
                    let other = dir.path().join("other");
                    std::fs::write(&other, b"tHe bytes of the upload").unwrap();
                    std::fs::rename(&other, &path).unwrap();
                }
            }
            place_staged(dir.path(), &mut s).await.unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), data, "{change}");
        }
    }
}
