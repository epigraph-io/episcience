//! Attaching a stored file to existing claims (backlog d2ab4f4e): the rules
//! shared by MCP `attach_figure` and the figure upload route, so a file whose
//! bytes arrive later is owned and linked exactly as an inline one.

use std::collections::BTreeMap;

use epigraph_db::Viewer;
use episcience_core::{BlobClaimRelation, BlobRef, Ownership, Visibility};
use episcience_db::errors::DbError;
use episcience_db::{BlobClaimRepository, BlobRepository, KernelClaimRepository, NewBlobClaim};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::upload_token::FigureSource;
use crate::errors::ApiError;

/// Longest figure label (characters), as the table's CHECK.
pub const MAX_LABEL_CHARS: usize = 200;
/// Longest source URL (characters), as the table's CHECK.
pub const MAX_SOURCE_URL_CHARS: usize = 2048;

/// The refusal when only public claims are named, of more than one group: the
/// owner is asked for, never guessed.
pub const NAME_AN_OWNER: &str = "the claims do not determine an owner for the file: name an \
     owner_group_id the caller may write (admin or writer)";

/// The refusal when a file's claims are all public and the caller did not say
/// who may read the file.
pub const CHOOSE_VISIBILITY: &str = "the claims are public, so say who may read the file: \
     visibility public (everyone, and no tool makes it private again) or group (its owner \
     group only)";

/// A link as reported to the caller.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinkView {
    pub claim_id: Uuid,
    pub relation: BlobClaimRelation,
    /// `false` when the same link was already there: it is left as it was, and
    /// the fields below are ITS fields, not the ones just sent.
    pub created: bool,
    pub figure_label: Option<String>,
    pub source_page: Option<i32>,
    pub bounding_box: Option<Vec<f64>>,
    pub source_url: Option<String>,
}

/// A file as it is stored. Attaching the same bytes again under another name
/// keeps the first name, and a file narrowed since stays narrowed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileView {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub owner_group_id: Option<Uuid>,
    pub visibility: Option<Visibility>,
}

impl From<&BlobRef> for FileView {
    fn from(b: &BlobRef) -> Self {
        Self {
            filename: b.filename.clone(),
            mime_type: b.mime_type.clone(),
            size_bytes: b.size_bytes,
            owner_group_id: b.owner_group_id,
            visibility: b.visibility,
        }
    }
}

/// One attached figure as reported to the caller.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FigureView {
    pub blob_id: Uuid,
    /// BLAKE3, the stored blob's hash (an external blob's declared hash).
    pub content_hash: String,
    /// SHA-256 of the file; absent only for an external blob that declared
    /// another hash.
    pub sha256: Option<String>,
    #[serde(flatten)]
    pub file: FileView,
    pub links: Vec<LinkView>,
}

/// Check and trim a figure's source fields; what the table's CHECKs would
/// refuse is refused here with a message.
///
/// # Errors
/// What is wrong with the field.
pub fn check_source(source: FigureSource) -> Result<FigureSource, String> {
    let figure_label = trimmed(source.figure_label);
    if let Some(l) = &figure_label {
        if l.chars().count() > MAX_LABEL_CHARS || l.chars().any(char::is_control) {
            return Err(format!(
                "figure_label must be at most {MAX_LABEL_CHARS} characters on one line"
            ));
        }
    }
    if source.source_page.is_some_and(|p| p < 1) {
        return Err("source_page starts at 1".into());
    }
    if source
        .bounding_box
        .is_some_and(|b| b.iter().any(|v| !v.is_finite()))
    {
        return Err("bounding_box needs four finite numbers".into());
    }
    let source_url = trimmed(source.source_url);
    if let Some(u) = &source_url {
        let rest = u
            .strip_prefix("https://")
            .or_else(|| u.strip_prefix("http://"));
        if rest.unwrap_or_default().is_empty()
            || u.chars().count() > MAX_SOURCE_URL_CHARS
            || u.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!(
                "source_url must be an http(s) URL of at most {MAX_SOURCE_URL_CHARS} characters"
            ));
        }
    }
    Ok(FigureSource {
        figure_label,
        source_page: source.source_page,
        bounding_box: source.bounding_box,
        source_url,
    })
}

fn trimmed(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The pair of a NEW file linked to `claims`.
///
/// * Any group claim: the file is `group` in that claim's group (two group
///   claims of different groups cannot share a file). The caller must be able
///   to write that group, and may not name another.
/// * Public claims only: `choice`, which has no default ([`CHOOSE_VISIBILITY`]:
///   a public file cannot be taken back), owned by the
///   named group, or without one by the claims' single owner. Otherwise
///   refused with [`NAME_AN_OWNER`]: the caller's personal group is never
///   assumed for a team's figures. The caller must be able to write the owner
///   of each claim ([`refuse_another_teams_public_claim`]).
///
/// A claim the caller cannot read is reported like a missing one.
pub async fn new_file_ownership(
    conn: &mut PgConnection,
    viewer: &Viewer,
    claims: &[Uuid],
    requested_group: Option<Uuid>,
    choice: Option<Visibility>,
) -> Result<Ownership, ApiError> {
    let mut group_owners = Vec::new();
    let mut public_owners = Vec::new();
    for id in claims {
        let (visibility, owner) = claim_pair(conn, viewer, *id).await?;
        let owners = if visibility == "public" {
            &mut public_owners
        } else {
            &mut group_owners
        };
        if !owners.contains(&owner) {
            owners.push(owner);
        }
    }
    let writable = |g: &Uuid| viewer.writable_groups().contains(g);
    match group_owners[..] {
        [] => {}
        [g] => {
            if requested_group.is_some_and(|r| r != g) {
                return Err(ApiError::Validation(
                    "a file linked to a group claim is owned by the claim's own group".into(),
                ));
            }
            if !writable(&g) {
                return Err(ApiError::Forbidden(
                    "attaching a file to a group claim needs write access to its owner group"
                        .into(),
                ));
            }
            return Ok(Ownership::new(g, Visibility::Group));
        }
        _ => {
            return Err(ApiError::Validation(
                "one file cannot be linked to group claims of different groups".into(),
            ))
        }
    }
    let owner = match (requested_group, &public_owners[..]) {
        (Some(g), _) if writable(&g) => g,
        (Some(_), _) => {
            return Err(ApiError::Forbidden(
                "owner_group_id is not a group the caller may write (admin or writer)".into(),
            ))
        }
        (None, [g]) if writable(g) => *g,
        (None, _) => return Err(ApiError::Validation(NAME_AN_OWNER.into())),
    };
    let visibility = choice.ok_or_else(|| ApiError::Validation(CHOOSE_VISIBILITY.into()))?;
    Ok(Ownership::new(owner, visibility))
}

/// Whether a stored file with this pair may be linked to `claims` (the
/// database refuses the same; this names the reason).
pub async fn check_stored_file(
    conn: &mut PgConnection,
    viewer: &Viewer,
    claims: &[Uuid],
    owner: Option<Uuid>,
    visibility: Option<Visibility>,
) -> Result<(), ApiError> {
    for id in claims {
        let (claim_visibility, claim_owner) = claim_pair(conn, viewer, *id).await?;
        if claim_visibility != "public"
            && (owner != Some(claim_owner) || visibility != Some(Visibility::Group))
        {
            return Err(ApiError::Validation(format!(
                "claim {id} is a group claim: it takes a file only from a group blob of its own \
                 group (attach the bytes instead of blob_id)"
            )));
        }
    }
    Ok(())
}

/// A claim's `(visibility, owner group)`, for a caller about to attach to it.
/// Every attach path reads its claims here.
async fn claim_pair(
    conn: &mut PgConnection,
    viewer: &Viewer,
    id: Uuid,
) -> Result<(String, Uuid), ApiError> {
    let (visibility, owner) = KernelClaimRepository::content_and_pair_as(&mut *conn, viewer, id)
        .await?
        .map(|(_, visibility, owner)| (visibility, owner))
        .ok_or_else(|| ApiError::NotFound(format!("claim {id} not found")))?;
    refuse_another_teams_public_claim(viewer, id, &visibility, owner)?;
    Ok((visibility, owner))
}

/// WHO MAY ATTACH TO A PUBLIC CLAIM: only someone who may write the group that
/// owns it. A policy choice, held here and nowhere else: without this one
/// call, anyone who can read a public claim may attach a file their own group
/// owns, and everything else still holds (`list_figures` tells such a file
/// apart and lists it last). Group claims have their own rule
/// ([`new_file_ownership`], [`check_stored_file`] and the table's guard).
fn refuse_another_teams_public_claim(
    viewer: &Viewer,
    id: Uuid,
    visibility: &str,
    owner: Uuid,
) -> Result<(), ApiError> {
    if visibility == "public" && !viewer.writable_groups().contains(&owner) {
        return Err(ApiError::Forbidden(format!(
            "attaching a file to public claim {id} needs write access to the group that owns it"
        )));
    }
    Ok(())
}

/// The id a figure's blob is stored under: the same file attached again by
/// the same agent under the same pair is the same blob, so a repeated call or
/// PUT adds nothing.
#[must_use]
pub fn figure_blob_id(agent: Uuid, owner: &Ownership, sha256: &[u8; 32]) -> Uuid {
    let mut h = Sha256::new();
    h.update(b"episcience-figure-blob-v1.");
    h.update(agent.as_bytes());
    h.update(owner.owner_group_id.as_bytes());
    h.update([u8::from(owner.visibility == Visibility::Public)]);
    h.update(sha256);
    let digest: [u8; 32] = h.finalize().into();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(id).into_uuid()
}

/// Refuse a new file whose blob ([`figure_blob_id`]) is already stored for
/// readers or an owner other than `owner`: the blob keeps the pair it has, so
/// the file would not be what the caller is told. One narrowed from public to
/// its group is not refused; it is attached and reported as `group`.
///
/// Checked before any file is placed.
pub async fn check_already_stored(
    conn: &mut PgConnection,
    viewer: &Viewer,
    blob_id: Uuid,
    owner: &Ownership,
) -> Result<(), ApiError> {
    let blob = match BlobRepository::get_readable(&mut *conn, blob_id, viewer).await {
        Ok(blob) => blob,
        Err(DbError::NotFound { .. }) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let widened =
        owner.visibility == Visibility::Group && blob.visibility != Some(Visibility::Group);
    if widened || blob.owner_group_id != Some(owner.owner_group_id) {
        return Err(ApiError::Conflict(format!(
            "these bytes are already stored as blob {blob_id} with another owner or for more \
             readers than this file may have; nothing was stored"
        )));
    }
    Ok(())
}

/// The links to write for one stored file.
pub struct FileLinks<'a> {
    pub blob_id: Uuid,
    pub sha256: Option<&'a [u8; 32]>,
    pub source: &'a FigureSource,
    pub links: &'a [(Uuid, BlobClaimRelation)],
}

/// Link each file to its claims. A link already there is left as it is, and
/// reported as it is.
///
/// The links are written in the order of their unique key, whatever the
/// caller's order: two calls that write the same links wait for one another
/// instead of deadlocking. The answer has the caller's order.
///
/// The claims are locked before the first link, in claim id order, the order of
/// every transaction that locks several claims.
///
/// # Errors
/// The position in `files` of the file that failed, and why.
pub async fn link_all(
    conn: &mut PgConnection,
    viewer: &Viewer,
    agent: Uuid,
    files: &[FileLinks<'_>],
) -> Result<Vec<Vec<LinkView>>, (usize, ApiError)> {
    let mut order: Vec<(usize, usize)> = files
        .iter()
        .enumerate()
        .flat_map(|(f, file)| (0..file.links.len()).map(move |l| (f, l)))
        .collect();
    order.sort_by_key(|&(f, l)| {
        let (claim, relation) = files[f].links[l];
        (files[f].blob_id, claim, relation.as_str())
    });
    // Each claim with the first file that names it, for the error's position.
    let mut claims: BTreeMap<Uuid, usize> = BTreeMap::new();
    for (f, file) in files.iter().enumerate() {
        for &(claim, _) in file.links {
            claims.entry(claim).or_insert(f);
        }
    }
    for (claim, f) in claims {
        KernelClaimRepository::lock_readable(&mut *conn, claim)
            .await
            .map_err(|e| (f, e.into()))?;
    }
    let mut views: Vec<Vec<Option<LinkView>>> =
        files.iter().map(|f| vec![None; f.links.len()]).collect();
    for (f, l) in order {
        let (claim, relation) = files[f].links[l];
        let view = link_one(&mut *conn, viewer, agent, &files[f], claim, relation)
            .await
            .map_err(|e| (f, e))?;
        views[f][l] = Some(view);
    }
    Ok(views
        .into_iter()
        .map(|file| file.into_iter().flatten().collect())
        .collect())
}

async fn link_one(
    conn: &mut PgConnection,
    viewer: &Viewer,
    agent: Uuid,
    file: &FileLinks<'_>,
    claim_id: Uuid,
    relation: BlobClaimRelation,
) -> Result<LinkView, ApiError> {
    let source = file.source;
    let created = BlobClaimRepository::link(
        &mut *conn,
        &NewBlobClaim {
            blob_id: file.blob_id,
            claim_id,
            relation,
            figure_label: source.figure_label.as_deref(),
            source_page: source.source_page,
            bounding_box: source.bounding_box,
            source_url: source.source_url.as_deref(),
            source_sha256: file.sha256,
            attached_by: agent,
        },
    )
    .await?;
    let mut view = LinkView {
        claim_id,
        relation,
        created,
        figure_label: source.figure_label.clone(),
        source_page: source.source_page,
        bounding_box: source.bounding_box.map(|b| b.to_vec()),
        source_url: source.source_url.clone(),
    };
    if !created {
        let kept =
            BlobClaimRepository::get_readable(&mut *conn, viewer, file.blob_id, claim_id, relation)
                .await?;
        view.figure_label = kept.figure_label;
        view.source_page = kept.source_page;
        view.bounding_box = kept.bounding_box;
        view.source_url = kept.source_url;
    }
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_fields_are_trimmed_and_checked() {
        let ok = check_source(FigureSource {
            figure_label: Some(" Figure 3 ".into()),
            source_page: Some(1),
            bounding_box: Some([0.0, 0.0, 1.0, 1.0]),
            source_url: Some("https://example.org/f.png".into()),
        })
        .unwrap();
        assert_eq!(ok.figure_label.as_deref(), Some("Figure 3"));
        let none = FigureSource::default;
        assert_eq!(
            check_source(FigureSource {
                figure_label: Some("  ".into()),
                ..none()
            })
            .unwrap(),
            none()
        );
        for bad in [
            FigureSource {
                figure_label: Some("x".repeat(MAX_LABEL_CHARS + 1)),
                ..none()
            },
            FigureSource {
                figure_label: Some("a\0b".into()),
                ..none()
            },
            FigureSource {
                source_page: Some(0),
                ..none()
            },
            FigureSource {
                bounding_box: Some([0.0, f64::NAN, 1.0, 1.0]),
                ..none()
            },
            FigureSource {
                source_url: Some("file:///etc/hosts".into()),
                ..none()
            },
            FigureSource {
                source_url: Some("https://".into()),
                ..none()
            },
            FigureSource {
                source_url: Some("https://a b".into()),
                ..none()
            },
        ] {
            assert!(check_source(bad.clone()).is_err(), "{bad:?}");
        }
    }

    // Kills: an id that ignores one of its inputs (a public and a group copy,
    // or two teams' copies, of one file would then collide).
    #[test]
    fn a_figures_blob_id_depends_on_agent_pair_and_bytes() {
        let (agent, g) = (Uuid::now_v7(), Uuid::now_v7());
        let base = figure_blob_id(agent, &Ownership::new(g, Visibility::Group), &[1; 32]);
        assert_eq!(
            base,
            figure_blob_id(agent, &Ownership::new(g, Visibility::Group), &[1; 32])
        );
        for other in [
            figure_blob_id(
                Uuid::now_v7(),
                &Ownership::new(g, Visibility::Group),
                &[1; 32],
            ),
            figure_blob_id(
                agent,
                &Ownership::new(Uuid::now_v7(), Visibility::Group),
                &[1; 32],
            ),
            figure_blob_id(agent, &Ownership::new(g, Visibility::Public), &[1; 32]),
            figure_blob_id(agent, &Ownership::new(g, Visibility::Group), &[2; 32]),
        ] {
            assert_ne!(base, other);
        }
    }
}
