//! Migration 5045 (`blob_claims`) on the APPLICATION login: which claim a blob
//! may be linked to, whose pair a link carries, who can see it, and how it
//! follows its blob. The write matrix and the policy shapes are held by
//! `rls_policies_test`, `policy_arms` and `tenancy_coverage`.

mod support;

use epigraph_core::TenancyDecl;
use episcience_core::BlobClaimRelation;
use episcience_db::tenancy::EpiscienceDb;
use episcience_db::{BlobClaimRepository, NewBlobClaim};
use sqlx::PgPool;
use support::{claim, claim_pair, principal, team_group, viewer_of, Principal, TestDb};
use uuid::Uuid;

struct World {
    db: TestDb,
    app: EpiscienceDb,
    /// Admin of `team`; also has a personal group.
    owner: Principal,
    /// Writer of `team`.
    writer: Principal,
    /// Reader of `team`.
    reader: Principal,
    /// Member of nothing but its own personal group.
    stranger: Principal,
    team: Uuid,
}

async fn world() -> World {
    let db = TestDb::fresh().await;
    let owner = principal(&db.admin, "bc-owner").await;
    let writer = principal(&db.admin, "bc-writer").await;
    let reader = principal(&db.admin, "bc-reader").await;
    let stranger = principal(&db.admin, "bc-stranger").await;
    let team = team_group(
        &db.admin,
        &owner,
        &[(writer.agent, "writer"), (reader.agent, "reader")],
    )
    .await;
    let app = support::app_db_for(&db.admin).await;
    World {
        db,
        app,
        owner,
        writer,
        reader,
        stranger,
        team,
    }
}

async fn blob(a: &PgPool, author: Uuid, vis: &str, owner: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO blobs (filename, mime_type, size_bytes, content_hash, uploader_id, \
                            owner_group_id, visibility) \
         VALUES ('fig.png', 'image/png', 3, decode(repeat('03', 32), 'hex'), $1, $2, $3) \
         RETURNING id",
    )
    .bind(author)
    .bind(owner)
    .bind(vis)
    .fetch_one(a)
    .await
    .expect("blob")
}

async fn group_claim(a: &PgPool, author: Uuid, g: Uuid) -> Uuid {
    let id = claim(
        a,
        author,
        &format!("group claim {}", Uuid::new_v4()),
        0.8,
        TenancyDecl::group(g),
    )
    .await;
    assert_eq!(claim_pair(a, id).await, ("group".to_string(), g));
    id
}

async fn public_claim(a: &PgPool, author: Uuid, g: Uuid) -> Uuid {
    let id = claim(
        a,
        author,
        &format!("public claim {}", Uuid::new_v4()),
        0.8,
        TenancyDecl::public(g),
    )
    .await;
    assert_eq!(claim_pair(a, id).await, ("public".to_string(), g));
    id
}

fn new_link(blob_id: Uuid, claim_id: Uuid, by: Uuid) -> NewBlobClaim<'static> {
    NewBlobClaim {
        blob_id,
        claim_id,
        relation: BlobClaimRelation::Illustrates,
        figure_label: None,
        source_page: None,
        bounding_box: None,
        source_url: None,
        source_sha256: None,
        attached_by: by,
    }
}

/// Write one link as `who` on the application login: the created flag, or the
/// refusal's `(SQLSTATE, message)`.
async fn link_as(
    w: &World,
    who: &Principal,
    new: &NewBlobClaim<'_>,
) -> Result<bool, (String, String)> {
    let v = viewer_of(&w.db.admin, who.agent).await;
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    match BlobClaimRepository::link(&mut *tx, new).await {
        Ok(created) => {
            tx.commit().await.expect("commit");
            Ok(created)
        }
        Err(episcience_db::errors::DbError::Sqlx(sqlx::Error::Database(d))) => Err((
            d.code().map(|c| c.to_string()).unwrap_or_default(),
            d.message().to_string(),
        )),
        Err(e) => panic!("unexpected error: {e}"),
    }
}

/// The blob ids `who` lists for `claim` through the application login.
async fn seen(w: &World, who: &Principal, claim: Uuid) -> Vec<Uuid> {
    let v = viewer_of(&w.db.admin, who.agent).await;
    let mut c = w.app.read_as(&v).await.expect("read_as");
    BlobClaimRepository::list_readable(&mut *c, &v, &[claim], None, None, 50)
        .await
        .expect("list")
        .into_iter()
        .map(|l| l.blob_id)
        .collect()
}

/// The same question put to row security alone (no viewer predicate).
async fn seen_raw(w: &World, who: &Principal, claim: Uuid) -> Vec<Uuid> {
    let v = viewer_of(&w.db.admin, who.agent).await;
    let mut c = w.app.read_as(&v).await.expect("read_as");
    sqlx::query_scalar("SELECT blob_id FROM blob_claims WHERE claim_id = $1")
        .bind(claim)
        .fetch_all(&mut *c)
        .await
        .expect("raw read")
}

async fn link_pair(a: &PgPool, blob: Uuid, claim: Uuid) -> (String, Uuid) {
    sqlx::query_as(
        "SELECT visibility::text, owner_group_id FROM blob_claims \
          WHERE blob_id = $1 AND claim_id = $2",
    )
    .bind(blob)
    .bind(claim)
    .fetch_one(a)
    .await
    .expect("link pair")
}

/// A link takes its blob's pair whatever the INSERT declares, keeps every
/// field, and a second identical link is a no-op that leaves the first as it
/// was. Kills: the inherit trigger dropped or honouring a declaration, a
/// column bound to the wrong parameter, `ON CONFLICT` turned into an update
/// or an error.
#[tokio::test]
async fn a_link_carries_its_blobs_pair_and_is_written_once() {
    let w = world().await;
    let a = &w.db.admin;
    let b = blob(a, w.writer.agent, "group", w.team).await;
    let c = public_claim(a, w.owner.agent, w.owner.personal_group).await;
    let sha = [0x5a_u8; 32];
    let full = NewBlobClaim {
        relation: BlobClaimRelation::IsFigureFor,
        figure_label: Some("Figure 3b"),
        source_page: Some(7),
        bounding_box: Some([1.5, 2.0, 300.25, 400.0]),
        source_url: Some("https://example.org/paper.pdf"),
        source_sha256: Some(&sha),
        ..new_link(b, c, w.writer.agent)
    };
    assert_eq!(link_as(&w, &w.writer, &full).await, Ok(true));
    assert_eq!(link_pair(a, b, c).await, ("group".to_string(), w.team));

    let again = NewBlobClaim {
        figure_label: Some("Figure 9"),
        ..full.clone()
    };
    assert_eq!(link_as(&w, &w.writer, &again).await, Ok(false));

    let v = viewer_of(a, w.writer.agent).await;
    let mut conn = w.app.read_as(&v).await.unwrap();
    let rows = BlobClaimRepository::list_readable(&mut *conn, &v, &[], Some(b), None, 50)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let r = &rows[0];
    assert_eq!((r.blob_id, r.claim_id), (b, c));
    assert_eq!(r.relation, "is_figure_for");
    assert_eq!(r.figure_label.as_deref(), Some("Figure 3b"));
    assert_eq!(r.source_page, Some(7));
    assert_eq!(r.bounding_box, Some(vec![1.5, 2.0, 300.25, 400.0]));
    assert_eq!(
        r.source_url.as_deref(),
        Some("https://example.org/paper.pdf")
    );
    assert_eq!(r.source_sha256.as_deref(), Some(&sha[..]));
    assert_eq!(r.attached_by, w.writer.agent);
    assert_eq!(
        (r.filename.as_str(), r.mime_type.as_str(), r.size_bytes),
        ("fig.png", "image/png", 3)
    );
    drop(conn);

    // A declared pair is overwritten, not honoured.
    let c2 = public_claim(a, w.owner.agent, w.owner.personal_group).await;
    let mut tx = w.app.write_as(&v).await.unwrap();
    sqlx::query(
        "INSERT INTO blob_claims (blob_id, claim_id, relation, attached_by, owner_group_id, visibility) \
         VALUES ($1, $2, 'data_for', $3, $4, 'public')",
    )
    .bind(b)
    .bind(c2)
    .bind(w.writer.agent)
    .bind(w.writer.personal_group)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(link_pair(a, b, c2).await, ("group".to_string(), w.team));
}

/// The claim guard, both ways round. A team claim takes a group blob of the
/// SAME team; it refuses a public blob of that team (the link would tell
/// everyone the claim exists), and a group blob of another group the same
/// caller may write. A public claim of someone else takes a blob of the
/// caller's own group. Kills: the guard dropped, its owner comparison or its
/// visibility comparison removed, a guard that refuses every foreign claim.
#[tokio::test]
async fn a_group_claim_takes_only_a_group_blob_of_its_own_group() {
    let w = world().await;
    let a = &w.db.admin;
    let who = &w.writer;
    let team_claim = group_claim(a, w.owner.agent, w.team).await;
    let same = blob(a, who.agent, "group", w.team).await;
    let public = blob(a, who.agent, "public", w.team).await;
    let other = blob(a, who.agent, "group", who.personal_group).await;

    assert_eq!(
        link_as(&w, who, &new_link(same, team_claim, who.agent)).await,
        Ok(true)
    );
    for (b, why) in [
        (public, "public blob"),
        (other, "blob of the caller's own group"),
    ] {
        let (code, msg) = link_as(&w, who, &new_link(b, team_claim, who.agent))
            .await
            .expect_err(why);
        assert_eq!(code, "42501", "{why}: {msg}");
        assert!(msg.contains("group blob of the claim's own group"), "{msg}");
    }

    let foreign_public = public_claim(a, w.stranger.agent, w.stranger.personal_group).await;
    assert_eq!(
        link_as(&w, who, &new_link(other, foreign_public, who.agent)).await,
        Ok(true)
    );
}

/// A caller that cannot see a claim or a blob gets the answer of a missing
/// one; a reader of the team cannot link its blob; nobody links in another
/// agent's name. Kills: either parent lookup made a definer (it would find
/// the hidden row), the author guard dropped, WITH CHECK on the read set.
#[tokio::test]
async fn hidden_parents_readers_and_borrowed_names_are_refused() {
    let w = world().await;
    let a = &w.db.admin;
    let s = &w.stranger;
    let own = blob(a, s.agent, "group", s.personal_group).await;
    let own_claim = public_claim(a, s.agent, s.personal_group).await;
    let hidden_claim = group_claim(a, w.owner.agent, w.team).await;
    let hidden_blob = blob(a, w.owner.agent, "group", w.team).await;

    for (new, what) in [
        (new_link(own, hidden_claim, s.agent), "claim"),
        (new_link(own, Uuid::now_v7(), s.agent), "claim"),
        (new_link(hidden_blob, own_claim, s.agent), "blob"),
        (new_link(Uuid::now_v7(), own_claim, s.agent), "blob"),
    ] {
        let (code, msg) = link_as(&w, s, &new).await.expect_err(what);
        assert_eq!(code, "23503", "{msg}");
        assert!(
            msg.starts_with(what) && msg.ends_with("is not visible"),
            "{msg}"
        );
    }

    let (code, msg) = link_as(
        &w,
        &w.reader,
        &new_link(hidden_blob, hidden_claim, w.reader.agent),
    )
    .await
    .expect_err("a reader writes nothing");
    assert_eq!(code, "42501", "{msg}");
    assert!(msg.contains("row-level security"), "{msg}");

    let (code, msg) = link_as(&w, s, &new_link(own, own_claim, w.owner.agent))
        .await
        .expect_err("another agent's name");
    assert_eq!(code, "42501", "{msg}");
    assert!(msg.contains("attached_by"), "{msg}");
}

/// Who sees a link: a team link, the team (reader included) and no one else;
/// a public link on a public claim, everyone, until the CLAIM is narrowed,
/// when only those who can read the claim still do. Held by row security
/// alone and by the repository's own predicate. Kills: the claim-visible
/// policy or the claim predicate dropped, a public arm on group rows.
#[tokio::test]
async fn a_link_is_seen_only_with_its_blob_and_its_claim() {
    let w = world().await;
    let a = &w.db.admin;
    let team_claim = group_claim(a, w.owner.agent, w.team).await;
    let team_blob = blob(a, w.writer.agent, "group", w.team).await;
    link_as(
        &w,
        &w.writer,
        &new_link(team_blob, team_claim, w.writer.agent),
    )
    .await
    .unwrap();
    for (who, want) in [
        (&w.writer, vec![team_blob]),
        (&w.reader, vec![team_blob]),
        (&w.stranger, vec![]),
    ] {
        assert_eq!(seen(&w, who, team_claim).await, want);
        assert_eq!(seen_raw(&w, who, team_claim).await, want);
    }

    let open_claim = public_claim(a, w.owner.agent, w.team).await;
    let open_blob = blob(a, w.writer.agent, "public", w.team).await;
    link_as(
        &w,
        &w.writer,
        &new_link(open_blob, open_claim, w.writer.agent),
    )
    .await
    .unwrap();
    assert_eq!(seen(&w, &w.stranger, open_claim).await, vec![open_blob]);
    sqlx::query("UPDATE claims SET visibility = 'group' WHERE id = $1")
        .bind(open_claim)
        .execute(a)
        .await
        .unwrap();
    assert_eq!(seen(&w, &w.stranger, open_claim).await, Vec::<Uuid>::new());
    assert_eq!(
        seen_raw(&w, &w.stranger, open_claim).await,
        Vec::<Uuid>::new()
    );
    assert_eq!(seen(&w, &w.reader, open_claim).await, vec![open_blob]);
}

/// The claim owner's files come before every other group's, whatever pages the
/// others claim, and are told apart; a cursor walks the whole list once, one
/// link at a time, across pages, missing pages and claims. Kills: ordering by
/// page first (three foreign links on page 1 then fill the owner's first
/// page), the owner comparison inverted, a cursor that skips or repeats a link
/// at a tie or at a missing page.
#[tokio::test]
async fn the_claim_owners_files_are_listed_first_and_a_cursor_reaches_every_link() {
    let w = world().await;
    let a = &w.db.admin;
    let s = &w.stranger;
    let c = public_claim(a, w.owner.agent, w.team).await;
    let c2 = public_claim(a, w.owner.agent, w.team).await;
    let mut foreign = Vec::new();
    for claim in [c, c, c, c2] {
        let b = blob(a, s.agent, "public", s.personal_group).await;
        let new = NewBlobClaim {
            source_page: Some(1),
            ..new_link(b, claim, s.agent)
        };
        assert_eq!(link_as(&w, s, &new).await, Ok(true));
        foreign.push(b);
    }
    let mut own = Vec::new();
    for (claim, page) in [(c, Some(9)), (c, None), (c, None), (c2, Some(2))] {
        let b = blob(a, w.writer.agent, "public", w.team).await;
        let new = NewBlobClaim {
            source_page: page,
            ..new_link(b, claim, w.writer.agent)
        };
        assert_eq!(link_as(&w, &w.writer, &new).await, Ok(true));
        own.push(b);
    }

    let v = viewer_of(a, w.reader.agent).await;
    let mut conn = w.app.read_as(&v).await.unwrap();
    let all = BlobClaimRepository::list_readable(&mut *conn, &v, &[c, c2], None, None, 50)
        .await
        .unwrap();
    assert_eq!(all.len(), 8);
    for (i, l) in all.iter().enumerate() {
        let (group, set) = if i < 4 {
            (w.team, &own)
        } else {
            (s.personal_group, &foreign)
        };
        assert_eq!((l.by_claim_owner, l.owner_group_id), (i < 4, group), "{i}");
        assert!(set.contains(&l.blob_id), "{i}");
    }

    let mut walked = Vec::new();
    let mut after = None;
    loop {
        let page =
            BlobClaimRepository::list_readable(&mut *conn, &v, &[c, c2], None, after.as_ref(), 1)
                .await
                .unwrap();
        let Some(l) = page.first() else { break };
        // As the tool sends it: through JSON.
        let text = serde_json::to_string(&l.cursor()).unwrap();
        after = Some(serde_json::from_str(&text).unwrap());
        walked.push(l.id);
        assert!(walked.len() <= 8, "the cursor does not advance");
    }
    assert_eq!(walked, all.iter().map(|l| l.id).collect::<Vec<_>>());
}

async fn set_blob_visibility(w: &World, who: &Principal, b: Uuid, vis: &str) -> Result<(), String> {
    let v = viewer_of(&w.db.admin, who.agent).await;
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    sqlx::query("SELECT set_config('episcience.allow_widen', 'yes', true)")
        .execute(&mut *tx)
        .await
        .expect("interlock");
    let r = sqlx::query("UPDATE blobs SET visibility = $2 WHERE id = $1")
        .bind(b)
        .bind(vis)
        .execute(&mut *tx)
        .await;
    match r {
        Ok(done) => {
            assert_eq!(done.rows_affected(), 1);
            tx.commit().await.expect("commit");
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Links follow their blob: narrowed with it, widened with it, and a blob
/// linked to a group claim is not widened at all. Another blob's link does not
/// move. Kills: the propagation trigger dropped, its join on the blob lost,
/// the widening refusal removed.
#[tokio::test]
async fn links_follow_their_blob_and_a_group_claims_blob_is_not_widened() {
    let w = world().await;
    let a = &w.db.admin;
    let who = &w.writer;
    let open_claim = public_claim(a, w.owner.agent, w.team).await;
    let b = blob(a, who.agent, "public", w.team).await;
    let bystander = blob(a, who.agent, "public", w.team).await;
    for x in [b, bystander] {
        link_as(&w, who, &new_link(x, open_claim, who.agent))
            .await
            .unwrap();
    }
    set_blob_visibility(&w, who, b, "group").await.unwrap();
    assert_eq!(link_pair(a, b, open_claim).await.0, "group");
    assert_eq!(link_pair(a, bystander, open_claim).await.0, "public");
    assert_eq!(seen(&w, &w.stranger, open_claim).await, vec![bystander]);

    set_blob_visibility(&w, who, b, "public").await.unwrap();
    assert_eq!(link_pair(a, b, open_claim).await.0, "public");

    set_blob_visibility(&w, who, b, "group").await.unwrap();
    let team_claim = group_claim(a, w.owner.agent, w.team).await;
    link_as(&w, who, &new_link(b, team_claim, who.agent))
        .await
        .unwrap();
    let e = set_blob_visibility(&w, who, b, "public")
        .await
        .expect_err("linked to a group claim");
    assert!(e.contains("cannot be made public"), "{e}");
    assert_eq!(link_pair(a, b, team_claim).await.0, "group");
}

/// A link to a group claim waits for a publication of its blob that is under
/// way, and is then refused, instead of copying the pair that is about to
/// change. Kills: the inherit trigger reading the blob without a lock (the
/// link commits at once, and a public blob is left on a group claim).
#[tokio::test]
async fn a_link_waits_for_a_change_of_its_blobs_visibility() {
    let w = world().await;
    let a = &w.db.admin;
    let who = &w.writer;
    let c = group_claim(a, w.owner.agent, w.team).await;
    let b = blob(a, who.agent, "group", w.team).await;
    let v = viewer_of(a, who.agent).await;
    let mut publishing = w.app.write_as(&v).await.unwrap();
    sqlx::query("SELECT set_config('episcience.allow_widen', 'yes', true)")
        .execute(&mut *publishing)
        .await
        .expect("interlock");
    sqlx::query("UPDATE blobs SET visibility = 'public' WHERE id = $1")
        .bind(b)
        .execute(&mut *publishing)
        .await
        .unwrap();

    let new = new_link(b, c, who.agent);
    let link = link_as(&w, who, &new);
    tokio::pin!(link);
    let early = tokio::time::timeout(std::time::Duration::from_secs(2), &mut link).await;
    assert!(early.is_err(), "the link did not wait: {early:?}");
    publishing.commit().await.unwrap();
    let (code, msg) = link.await.expect_err("the blob is public now");
    assert_eq!(code, "42501", "{msg}");
    assert!(msg.contains("group blob of the claim's own group"), "{msg}");
}

/// A link of a sample's blob follows the sample: the propagation from samples
/// reaches blobs, whose own reaches the links. Kills: a blobs trigger that
/// does not fire for the propagation's own UPDATE.
#[tokio::test]
async fn a_sample_narrowing_reaches_the_links_of_its_blobs() {
    let w = world().await;
    let a = &w.db.admin;
    let sample: Uuid = sqlx::query_scalar(
        "INSERT INTO samples (name, sample_type, prepared_by, content_hash, owner_group_id, visibility) \
         VALUES ('s', 'chemical', $1, decode(repeat('01', 32), 'hex'), $2, 'public') RETURNING id",
    )
    .bind(w.writer.agent)
    .bind(w.team)
    .fetch_one(a)
    .await
    .unwrap();
    let b: Uuid = sqlx::query_scalar(
        "INSERT INTO blobs (filename, mime_type, size_bytes, content_hash, uploader_id, sample_id) \
         VALUES ('f', 'image/png', 1, decode(repeat('04', 32), 'hex'), $1, $2) RETURNING id",
    )
    .bind(w.writer.agent)
    .bind(sample)
    .fetch_one(a)
    .await
    .unwrap();
    let c = public_claim(a, w.owner.agent, w.team).await;
    link_as(&w, &w.writer, &new_link(b, c, w.writer.agent))
        .await
        .unwrap();
    assert_eq!(link_pair(a, b, c).await.0, "public");
    sqlx::query("UPDATE samples SET visibility = 'group' WHERE id = $1")
        .bind(sample)
        .execute(a)
        .await
        .unwrap();
    assert_eq!(link_pair(a, b, c).await, ("group".to_string(), w.team));
}

/// A link cannot be moved to another blob or claim, nor its pair edited.
/// Kills: either pin dropped.
#[tokio::test]
async fn a_links_ends_and_pair_are_pinned() {
    let w = world().await;
    let a = &w.db.admin;
    let who = &w.writer;
    let b = blob(a, who.agent, "group", w.team).await;
    let b2 = blob(a, who.agent, "group", w.team).await;
    let c = public_claim(a, w.owner.agent, w.team).await;
    let c2 = public_claim(a, w.owner.agent, w.team).await;
    link_as(&w, who, &new_link(b, c, who.agent)).await.unwrap();
    let v = viewer_of(a, who.agent).await;
    for set in [
        format!("blob_id = '{b2}'"),
        format!("claim_id = '{c2}'"),
        "visibility = 'public'".to_string(),
        format!("owner_group_id = '{}'", who.personal_group),
    ] {
        let mut tx = w.app.write_as(&v).await.unwrap();
        let r = sqlx::query(&format!("UPDATE blob_claims SET {set} WHERE blob_id = $1"))
            .bind(b)
            .execute(&mut *tx)
            .await;
        assert!(r.is_err(), "{set} was accepted");
    }
    // The control: an unpinned column of the same row is editable.
    let mut tx = w.app.write_as(&v).await.unwrap();
    let n = sqlx::query("UPDATE blob_claims SET figure_label = 'Fig. 1' WHERE blob_id = $1")
        .bind(b)
        .execute(&mut *tx)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(n, 1);
}

/// Each CHECK refuses the row it exists to refuse, by name. Kills: any one
/// dropped or loosened; a relation the application writes missing from the
/// list.
#[tokio::test]
async fn each_check_refuses_its_row_and_every_relation_is_admitted() {
    let w = world().await;
    let a = &w.db.admin;
    let b = blob(a, w.writer.agent, "public", w.team).await;
    let c = public_claim(a, w.owner.agent, w.team).await;
    for r in BlobClaimRelation::ALL {
        let new = NewBlobClaim {
            relation: r,
            ..new_link(b, c, w.writer.agent)
        };
        assert!(BlobClaimRepository::link(a, &new).await.unwrap(), "{r:?}");
    }
    for (column, value, check) in [
        ("relation", "'proves'", "blob_claims_relation_known"),
        ("figure_label", "''", "blob_claims_figure_label_shape"),
        (
            "figure_label",
            "repeat('x', 201)",
            "blob_claims_figure_label_shape",
        ),
        ("source_page", "0", "blob_claims_source_page_positive"),
        (
            "bounding_box",
            "ARRAY[1,2,3]::float8[]",
            "blob_claims_bounding_box_shape",
        ),
        (
            "bounding_box",
            "ARRAY[1,2,3,NULL]::float8[]",
            "blob_claims_bounding_box_shape",
        ),
        (
            "bounding_box",
            "ARRAY[[1,2],[3,4]]::float8[]",
            "blob_claims_bounding_box_shape",
        ),
        (
            "bounding_box",
            "'{}'::float8[]",
            "blob_claims_bounding_box_shape",
        ),
        (
            "source_url",
            "'javascript://x'",
            "blob_claims_source_url_shape",
        ),
        (
            "source_url",
            "'https://a b'",
            "blob_claims_source_url_shape",
        ),
        (
            "source_sha256",
            "'\\x00'::bytea",
            "blob_claims_source_sha256_length",
        ),
    ] {
        let r = sqlx::query(&format!(
            "UPDATE blob_claims SET {column} = {value} WHERE blob_id = $1 AND relation = 'illustrates'"
        ))
        .bind(b)
        .execute(a)
        .await;
        let Err(sqlx::Error::Database(d)) = r else {
            panic!("{column} = {value} was not refused: {r:?}");
        };
        assert_eq!(d.constraint(), Some(check), "{column} = {value}");
    }
}

/// `5045-undo.sql` refuses while a link exists, changing nothing; with no
/// link it drops the table, its
/// functions and the trigger on `blobs`, a blob's visibility still changes,
/// and `run` re-applies it. Kills: the data-loss guard removed, a function or
/// the trigger left behind (the re-apply fails on "already exists", or every
/// blob update fails on the missing table).
#[tokio::test]
async fn the_5045_undo_refuses_links_and_run_reapplies_it() {
    const UNDO: &str = include_str!("../../../docs/runbooks/5045-undo.sql");
    let w = world().await;
    let a = &w.db.admin;
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5059-undo.sql"))
        .execute(a)
        .await
        .expect("5059 is undone first");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5058-undo.sql"))
        .execute(a)
        .await
        .expect("5058 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5057-undo.sql"))
        .execute(a)
        .await
        .expect("5057 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5056-undo.sql"))
        .execute(a)
        .await
        .expect("5056 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5054-undo.sql"))
        .execute(a)
        .await
        .expect("5054 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5052-undo.sql"))
        .execute(a)
        .await
        .expect("5052 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5051-undo.sql"))
        .execute(a)
        .await
        .expect("5051 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5050-undo.sql"))
        .execute(a)
        .await
        .expect("5050 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5048-undo.sql"))
        .execute(a)
        .await
        .expect("5048 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5047-undo.sql"))
        .execute(a)
        .await
        .expect("5047 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5046-undo.sql"))
        .execute(a)
        .await
        .expect("5046 is undone next");
    let b = blob(a, w.writer.agent, "public", w.team).await;
    let c = public_claim(a, w.owner.agent, w.team).await;
    link_as(&w, &w.writer, &new_link(b, c, w.writer.agent))
        .await
        .unwrap();
    let e = sqlx::raw_sql(UNDO)
        .execute(a)
        .await
        .expect_err("a link exists")
        .to_string();
    assert!(e.contains("blob links exist"), "{e}");
    assert_eq!(seen(&w, &w.writer, c).await, vec![b]);

    sqlx::query("DELETE FROM blob_claims")
        .execute(a)
        .await
        .unwrap();
    sqlx::raw_sql(UNDO).execute(a).await.expect("undo");
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM pg_class WHERE relname = 'blob_claims') \
              + (SELECT count(*) FROM pg_proc WHERE proname IN ('episcience_inherit_from_blob', \
                    'episcience_blob_claim_guard', 'episcience_propagate_blob_tenancy'))",
    )
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!(left, 0);
    set_blob_visibility(&w, &w.writer, b, "group")
        .await
        .unwrap();

    let mut conn = episcience_db::ledger::connect_with(w.db.admin_options())
        .await
        .unwrap();
    episcience_db::ledger::run(&mut conn).await.expect("re-run");
    episcience_db::ledger::verify(&mut conn)
        .await
        .expect("verify passes");
}
