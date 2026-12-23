//! Stored files through the real REST router: a damaged file is repaired by
//! uploading the same bytes again, a download is read from disk as it is sent,
//! and its `Content-Disposition` carries any file name. And, on two
//! connections, a sample's status changes only from the status the transition
//! was checked against.
//!
//! Run with `DATABASE_URL` pointing at a migrated throwaway `*_test` database
//! (`scripts/e1-test-db.sh <batch> -- cargo test --test stored_files_test`).
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH};
use axum::http::{Request, Response, StatusCode};
use axum_test::multipart::{MultipartForm, Part};
use axum_test::TestServer;
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::middleware::JwtConfig;
use episcience_api::state::ElnState;
use episcience_core::SampleStatus;
use episcience_db::SampleRepository;
use futures_util::StreamExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use testdb::Principal;
use tower::ServiceExt;
use uuid::Uuid;

#[path = "support/token.rs"]
mod token;
use token::{jwt_secret_bytes, mint_test_jwt};

struct Rig {
    pool: PgPool,
    blobs: tempfile::TempDir,
    router: axum::Router,
    server: TestServer,
    who: Principal,
}

async fn rig() -> Rig {
    let pool = testdb::shared_pool("DATABASE_URL").await;
    let blobs = tempfile::TempDir::new().unwrap();
    let embedder: Arc<dyn EmbeddingService> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let router = episcience_api::create_router(ElnState {
        db: testdb::app_db_for(&pool).await,
        record_signer: None,
        blob_dir: blobs.path().to_path_buf(),
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        max_upload_bytes: 4 * 1024 * 1024,
        embedder,
    });
    let who = testdb::principal(&pool, "stored-files").await;
    Rig {
        server: TestServer::new(router.clone()).expect("build TestServer"),
        pool,
        blobs,
        router,
        who,
    }
}

impl Rig {
    fn bearer(&self) -> String {
        format!("Bearer {}", mint_test_jwt(self.who.agent))
    }

    async fn upload(&self, data: &[u8], filename: &str) -> Uuid {
        self.upload_to(data, filename, None).await
    }

    async fn upload_to(&self, data: &[u8], filename: &str, sample: Option<Uuid>) -> Uuid {
        let mut form = MultipartForm::new()
            .add_part(
                "file",
                Part::bytes(data.to_vec())
                    .file_name(filename)
                    .mime_type("application/octet-stream"),
            )
            .add_text("uploader_id", self.who.agent.to_string())
            .add_text("owner_group_id", self.who.personal_group.to_string())
            .add_text("visibility", "group");
        if let Some(s) = sample {
            form = form.add_text("sample_id", s.to_string());
        }
        let resp = self
            .server
            .post("/api/v1/eln/blobs")
            .add_header(AUTHORIZATION, self.bearer().parse().unwrap())
            .multipart(form)
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
        resp.json::<Value>()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// A group sample of the caller's, status `prepared`.
    async fn sample(&self) -> Uuid {
        sqlx::query_scalar(
        "INSERT INTO samples (name, sample_type, prepared_by, content_hash, owner_group_id, visibility) \
         VALUES ('s', 'chemical', $1, decode(repeat('01', 32), 'hex'), $2, 'group') RETURNING id",
    )
    .bind(self.who.agent)
    .bind(self.who.personal_group)
    .fetch_one(&self.pool)
    .await
    .unwrap()
    }

    async fn download(&self, blob: Uuid) -> Response<Body> {
        let req = Request::get(format!("/api/v1/eln/blobs/{blob}/download"))
            .header(AUTHORIZATION, self.bearer())
            .body(Body::empty())
            .unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp
    }

    async fn integrity_ok(&self, blob: Uuid) -> Value {
        self.server
            .get(&format!("/api/v1/eln/blobs/{blob}/verify"))
            .add_header(AUTHORIZATION, self.bearer().parse().unwrap())
            .await
            .json::<Value>()["integrity_ok"]
            .clone()
    }
}

fn stored_file(dir: &Path) -> PathBuf {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                found.push(p);
            }
        }
    }
    assert_eq!(found.len(), 1, "{found:?}");
    found.pop().unwrap()
}

/// The chunks of a response body.
async fn chunks(resp: Response<Body>) -> Vec<Vec<u8>> {
    let mut stream = resp.into_body().into_data_stream();
    let mut out = Vec::new();
    while let Some(c) = stream.next().await {
        out.push(c.expect("body chunk").to_vec());
    }
    out
}

/// A stored file is cut short on disk; uploading the same bytes again repairs
/// it, for the new blob and for the one uploaded first. Kills: an upload
/// discarded because a file of its hash exists.
#[tokio::test]
async fn uploading_the_same_bytes_repairs_a_truncated_stored_file() {
    let r = rig().await;
    let data = format!("stored bytes {}", Uuid::now_v7()).into_bytes();
    let first = r.upload(&data, "a.bin").await;
    let path = stored_file(r.blobs.path());
    std::fs::write(&path, &data[..5]).unwrap();
    assert_eq!(r.integrity_ok(first).await, json!(false));

    let again = r.upload(&data, "a.bin").await;
    assert_eq!(stored_file(r.blobs.path()), path, "nothing else is left");
    for blob in [first, again] {
        assert_eq!(r.integrity_ok(blob).await, json!(true));
        assert_eq!(chunks(r.download(blob).await).await.concat(), data);
    }
}

/// While an upload to a sample hashes the file already stored, the sample can be
/// updated. The stored file is a named pipe, so the hash waits for as long as
/// the test holds the pipe's other end. Kills: a hash inside the transaction
/// that inserted the blob (the update waits for the sample's lock).
#[tokio::test]
async fn a_sample_can_be_updated_while_an_upload_hashes_the_stored_file() {
    let r = rig().await;
    let sample = r.sample().await;
    let data = format!("stored bytes {}", Uuid::now_v7()).into_bytes();
    let first = r.upload(&data, "a.bin").await;
    let path = stored_file(r.blobs.path());
    std::fs::remove_file(&path).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(made.unwrap().success(), "mkfifo");

    let changes = async {
        // Opening the pipe to write returns once the hash has opened it to read.
        let pipe = path.clone();
        let held = tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new().write(true).open(pipe).unwrap()
        })
        .await
        .unwrap();
        let update = sqlx::query("UPDATE samples SET name = 'renamed' WHERE id = $1")
            .bind(sample)
            .execute(&r.pool);
        let updated = tokio::time::timeout(std::time::Duration::from_secs(5), update).await;
        drop(held);
        updated
    };
    let (again, updated) = tokio::join!(r.upload_to(&data, "a.bin", Some(sample)), changes);
    let updated = updated.expect("the update waited for the upload's hash");
    assert_eq!(updated.unwrap().rows_affected(), 1);
    for blob in [first, again] {
        assert_eq!(chunks(r.download(blob).await).await.concat(), data);
    }
}

/// A 1 MiB download arrives whole, with its length, in chunks of at most
/// 64 KiB. Kills: a handler that reads the file into one buffer (one 1 MiB
/// chunk).
#[tokio::test]
async fn a_download_is_sent_in_chunks_with_its_length() {
    let r = rig().await;
    let data: Vec<u8> = (0..1024 * 1024u32).map(|i| (i * 31 % 251) as u8).collect();
    let blob = r.upload(&data, "big.bin").await;
    let resp = r.download(blob).await;
    assert_eq!(resp.headers()[CONTENT_LENGTH], data.len().to_string());
    let got = chunks(resp).await;
    let largest = got.iter().map(Vec::len).max().unwrap();
    assert!(largest <= 64 * 1024, "a chunk of {largest} bytes");
    assert!(got.concat() == data, "the bytes differ");
}

/// A name with a quote, a backslash, a line break, a semicolon and non-ASCII
/// letters: the quoted `filename` stays one quoted string and `filename*`
/// carries the exact name. The name is set in the row, so no client's
/// multipart encoding is involved. Kills: the raw name between quotes (a
/// parameter of the name's own, or a 500 for the line break).
#[tokio::test]
async fn a_download_encodes_its_file_name() {
    let r = rig().await;
    let blob = r.upload(b"named", "plain name.txt").await;
    let header = |resp: Response<Body>| {
        resp.headers()[CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        header(r.download(blob).await),
        "attachment; filename=\"plain name.txt\"; filename*=UTF-8''plain%20name.txt"
    );
    sqlx::query("UPDATE blobs SET filename = $2 WHERE id = $1")
        .bind(blob)
        .bind("a\"; filename=\"b\\é\r\n.txt")
        .execute(&r.pool)
        .await
        .unwrap();
    assert_eq!(
        header(r.download(blob).await),
        "attachment; filename=\"a_; filename=_b____.txt\"; \
         filename*=UTF-8''a%22%3B%20filename%3D%22b%5C%C3%A9%0D%0A.txt"
    );
}

/// One change to a final status is held open while a second one, checked
/// against the old status, starts: after the first commits the second is
/// refused with 409 and the final status stays. Kills: an update that does not
/// compare the status it was checked against.
#[tokio::test]
async fn a_status_change_checked_against_an_old_status_is_refused() {
    let r = rig().await;
    let sample = r.sample().await;
    let db = testdb::app_db_for(&r.pool).await;
    let viewer = testdb::viewer_of(&r.pool, r.who.agent).await;
    let mut first = db.write_as(&viewer).await.unwrap();
    SampleRepository::update_status_as(
        &mut first,
        sample,
        SampleStatus::Prepared,
        SampleStatus::Disposed,
        &viewer,
    )
    .await
    .expect("the first change");

    let second = async {
        r.server
            .patch(&format!("/api/v1/eln/samples/{sample}/status"))
            .add_header(AUTHORIZATION, r.bearer().parse().unwrap())
            .json(&json!({"status": "in_use"}))
            .await
    };
    tokio::pin!(second);
    let early = tokio::time::timeout(std::time::Duration::from_secs(2), &mut second).await;
    assert!(early.is_err(), "the second change did not wait");
    first.commit().await.unwrap();
    let resp = second.await;
    let status: String = sqlx::query_scalar("SELECT status FROM samples WHERE id = $1")
        .bind(sample)
        .fetch_one(&r.pool)
        .await
        .unwrap();
    assert_eq!(status, "disposed", "the final status stays");
    assert_eq!(resp.status_code(), StatusCode::CONFLICT, "{}", resp.text());
}
