//! Ownership decisions for EpiScience writes: the application half of the
//! tenancy model (the database half is the row guards of migration 5035).
//!
//! A human's EpiScience data is owned like their kernel data: by a GROUP.
//! A root write (a synthesis, sample, protocol, or a blob without a sample)
//! is owned by the group the request names, if the caller may write it, and
//! otherwise by the caller's default group (the kernel's
//! `ClaimRepository::default_decl_for_author`: the operator's group for an
//! operated agent, else the caller's own personal group). A read shows a row
//! to members of its owner group, or to everyone when it is `public`; an edit
//! needs `admin` or `writer` in the owner group. Authorship (`agent_id`,
//! `prepared_by`, ...) is recorded, never consulted for access.

use epigraph_core::TenancyDecl;
use epigraph_db::{ClaimRepository, Viewer};
use episcience_core::synthesis::Synthesis;
use episcience_core::{Ownership, Sample, Visibility};
use episcience_db::ProtocolRepository;
use serde::Deserialize;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::errors::ApiError;

/// The message every retired-share surface returns (HTTP 410).
pub const SHARES_RETIRED: &str =
    "synthesis shares are retired: own the synthesis in a team group (owner_group_id) instead";

/// A visibility as a request may spell it. `private` is an alias of `group`;
/// `shared` is retired (410): the kernel's only sharing primitive is group
/// ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestedVisibility {
    Group,
    Private,
    Public,
    Shared,
}

impl RequestedVisibility {
    /// The stored visibility, or 410 for the retired `shared`.
    pub fn resolve(self) -> Result<Visibility, ApiError> {
        match self {
            Self::Group | Self::Private => Ok(Visibility::Group),
            Self::Public => Ok(Visibility::Public),
            Self::Shared => Err(ApiError::Gone(SHARES_RETIRED.into())),
        }
    }

    /// Parse the MCP spelling (a plain string).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "group" => Ok(Self::Group),
            "private" => Ok(Self::Private),
            "public" => Ok(Self::Public),
            "shared" => Ok(Self::Shared),
            other => Err(format!(
                "visibility must be one of: group | public (\"private\" is accepted as group); got \"{other}\""
            )),
        }
    }
}

/// The tenancy a request asked for, before it is checked against the caller's
/// groups or a parent row. A field the request left out is `None`, never a
/// default, so that what was asked can be told apart from what applies when
/// nothing was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestedOwnership {
    pub owner_group_id: Option<Uuid>,
    pub visibility: Option<Visibility>,
}

impl RequestedOwnership {
    /// # Errors
    /// 410 for the retired `shared`.
    pub fn new(
        owner_group_id: Option<Uuid>,
        visibility: Option<RequestedVisibility>,
    ) -> Result<Self, ApiError> {
        Ok(Self {
            owner_group_id,
            visibility: visibility.map(RequestedVisibility::resolve).transpose()?,
        })
    }

    /// [`Self::new`] for a surface that carries the visibility as a plain
    /// string (MCP, multipart).
    ///
    /// # Errors
    /// 422 for an unknown visibility, 410 for the retired `shared`.
    pub fn parse(owner_group_id: Option<Uuid>, visibility: Option<&str>) -> Result<Self, ApiError> {
        let visibility = visibility
            .map(RequestedVisibility::parse)
            .transpose()
            .map_err(ApiError::Validation)?;
        Self::new(owner_group_id, visibility)
    }
}

/// A body identity field (`prepared_by`, `authored_by`, `uploader_id`,
/// `agent_id`): optional, and when present it must be the authenticated
/// caller (403 otherwise). The database binds the author to the principal
/// anyway (the author guard of 5035); this keeps the answer a clear 403
/// rather than a guard refusal, for one release.
pub fn bound_identity(
    field: &str,
    supplied: Option<Uuid>,
    principal: Uuid,
) -> Result<Uuid, ApiError> {
    match supplied {
        Some(id) if id != principal => Err(ApiError::Forbidden(format!(
            "{field} must be the authenticated caller (omit it to default to the caller)"
        ))),
        _ => Ok(principal),
    }
}

/// The refusal of a write that names no owner group when the caller's
/// default group is one it may not write.
pub const NO_WRITABLE_DEFAULT_GROUP: &str =
    "the caller may not write its default owner group (its personal group): name an \
     owner_group_id the caller may write (admin or writer) where the request accepts one";

/// The caller's default owner group: the kernel's own answer for a claim the
/// caller would author (`default_decl_for_author`), and only if the caller may
/// WRITE it. A caller whose personal membership is revoked (the kernel raises
/// `MembershipRevoked`) or whose default group is not in its writable set
/// (e.g. a team writer with no live personal group) gets 403 naming
/// `owner_group_id`, never 500, and never a group chosen on its behalf.
pub async fn default_group(conn: &mut PgConnection, viewer: &Viewer) -> Result<Uuid, ApiError> {
    let principal = viewer
        .principal()
        .ok_or_else(|| ApiError::Forbidden("a write needs an authenticated principal".into()))?;
    let decl = match ClaimRepository::default_decl_for_author(conn, principal).await {
        Ok(decl) => decl,
        Err(
            epigraph_db::DbError::MembershipRevoked { .. }
            | epigraph_db::DbError::PersonalGroupNotOwned { .. },
        ) => return Err(ApiError::Forbidden(NO_WRITABLE_DEFAULT_GROUP.into())),
        Err(e) => return Err(e.into()),
    };
    let group = decl.owner_group_bind().ok_or_else(|| {
        ApiError::Internal("the caller's default declaration names no group".into())
    })?;
    if viewer.writable_groups().contains(&group) {
        Ok(group)
    } else {
        Err(ApiError::Forbidden(NO_WRITABLE_DEFAULT_GROUP.into()))
    }
}

/// The pair of a ROOT write. A named `owner_group_id` must be one of the
/// caller's writable groups (403 before anything is written); without one,
/// the caller's default group.
pub async fn root_ownership(
    conn: &mut PgConnection,
    viewer: &Viewer,
    requested_group: Option<Uuid>,
    visibility: Visibility,
) -> Result<Ownership, ApiError> {
    let group = match requested_group {
        Some(g) if viewer.writable_groups().contains(&g) => g,
        Some(_) => {
            return Err(ApiError::Forbidden(
                "owner_group_id is not a group the caller may write (admin or writer)".into(),
            ))
        }
        None => default_group(conn, viewer).await?,
    };
    Ok(Ownership::new(group, visibility))
}

/// The pair of a synthesis created under `parent` (a refinement). A child of
/// a NON-public parent stays in the parent's owner group: the caller must be
/// able to write that group and may not name another (403; the database
/// refuses the same with 42501), and it is `group` whatever the request asked
/// (the database stores the same from 5035 on; a public child would copy the
/// parent's query into a world-readable row). A public parent does not
/// constrain the child.
pub async fn child_ownership(
    conn: &mut PgConnection,
    viewer: &Viewer,
    parent: &Synthesis,
    requested_group: Option<Uuid>,
    visibility: Visibility,
) -> Result<Ownership, ApiError> {
    if parent.visibility == Visibility::Public {
        return root_ownership(conn, viewer, requested_group, visibility).await;
    }
    let parent_group = parent
        .owner_group_id
        .ok_or_else(|| ApiError::NotFound(format!("synthesis {} not found", parent.id)))?;
    if requested_group.is_some_and(|g| g != parent_group) {
        return Err(ApiError::Forbidden(
            "a refinement of a non-public synthesis is owned by the parent's group".into(),
        ));
    }
    if !viewer.writable_groups().contains(&parent_group) {
        return Err(ApiError::Forbidden(
            "refining a non-public synthesis needs write access to its owner group".into(),
        ));
    }
    Ok(Ownership::new(parent_group, Visibility::Group))
}

/// Refuse a request that names more prerequisites than a synthesis may have.
pub fn check_prerequisite_count(prerequisites: &[Uuid]) -> Result<(), ApiError> {
    let max = episcience_db::SynthesisRepository::MAX_PREREQUISITES;
    if prerequisites.len() > max {
        return Err(ApiError::Validation(format!(
            "prereq_synthesis_ids names {} syntheses; the limit is {max}",
            prerequisites.len()
        )));
    }
    Ok(())
}

/// Fail closed at birth: a synthesis asked to be `public` whose prerequisites
/// are not all public is stored `group` (the database's insert guard does the
/// same from 5035 on; this covers the deploy window before it). The caller
/// has already established it can read every prerequisite.
pub async fn narrow_for_prerequisites(
    conn: &mut PgConnection,
    viewer: &Viewer,
    visibility: Visibility,
    prerequisites: &[Uuid],
) -> Result<Visibility, ApiError> {
    if visibility != Visibility::Public {
        return Ok(visibility);
    }
    for id in prerequisites {
        let p = episcience_db::SynthesisRepository::get_readable(&mut *conn, *id, viewer).await?;
        if p.visibility != Visibility::Public {
            return Ok(Visibility::Group);
        }
    }
    Ok(visibility)
}

/// Whether the caller may write `group` and it is a TEAM group, not somebody's
/// personal group. Row security shows the caller only groups it belongs to, so
/// the writable set is asked first.
pub async fn is_writable_team(
    conn: &mut PgConnection,
    viewer: &Viewer,
    group: Uuid,
) -> Result<bool, ApiError> {
    if !viewer.writable_groups().contains(&group) {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM groups WHERE id = $1 AND kind = 'team')")
        .bind(group)
        .fetch_one(conn)
        .await
        .map_err(|e| epigraph_db::DbError::from(e).into())
}

/// The tenancy declaration of an observation claim: as private as its sample
/// (`('group', <the sample's group>)`) when the sample is `group`; otherwise
/// `public`. A public observation is owned by the sample's team when the
/// caller may write in that team. For any other sample (one owned by a
/// personal or `community` group, or by a team the caller may not write in) it
/// is owned by the caller's default group, which the caller must be able to
/// write ([`default_group`]). Never the world or seed group.
pub async fn observation_decl(
    conn: &mut PgConnection,
    viewer: &Viewer,
    sample: &Sample,
) -> Result<TenancyDecl, ApiError> {
    match (sample.visibility, sample.owner_group_id) {
        (Some(Visibility::Group), Some(g)) => Ok(TenancyDecl::group(g)),
        (Some(Visibility::Public), Some(g)) if is_writable_team(conn, viewer, g).await? => {
            Ok(TenancyDecl::public(g))
        }
        _ => Ok(TenancyDecl::public(default_group(conn, viewer).await?)),
    }
}

/// The pair of a blob: a blob attached to a sample takes the sample's pair
/// (the database enforces the same); an unattached blob is a root, taking the
/// requested pair (`public` and the caller's default group when the request
/// names none).
///
/// A request is never answered with a WIDER blob than it asked for. A `group`
/// blob on a `public` sample cannot be stored, so it is refused (422), as is
/// an owner group other than the sample's (403). A `public` blob on a `group`
/// sample is `group`.
pub async fn blob_ownership(
    conn: &mut PgConnection,
    viewer: &Viewer,
    sample: Option<&Sample>,
    requested: RequestedOwnership,
) -> Result<Ownership, ApiError> {
    let Some(s) = sample else {
        let visibility = requested.visibility.unwrap_or(Visibility::Public);
        return root_ownership(conn, viewer, requested.owner_group_id, visibility).await;
    };
    let (Some(group), Some(visibility)) = (s.owner_group_id, s.visibility) else {
        return Err(ApiError::NotFound(format!("sample {} not found", s.id)));
    };
    if requested.owner_group_id.is_some_and(|g| g != group) {
        return Err(ApiError::Forbidden(
            "a blob attached to a sample is owned by the sample's group".into(),
        ));
    }
    if requested.visibility == Some(Visibility::Group) && visibility == Visibility::Public {
        return Err(ApiError::Validation(
            "a blob attached to a public sample is public: attach it to a group sample, or \
             store it without a sample, to keep it to the group"
                .into(),
        ));
    }
    Ok(Ownership::new(group, visibility))
}

/// The pair of a protocol. A new protocol (a root) takes the requested
/// visibility (`public` by default on both surfaces; `group` keeps it to
/// members of its owner group) in the requested or default group.
///
/// A supersede needs WRITE access to the superseded protocol's group: a new
/// version of someone else's protocol is a fork (a new root), not a
/// supersede. 404 when the caller cannot read the superseded protocol, 403
/// when it can read but not write it. A new version of a `group` protocol
/// stays in the predecessor's group and stays `group`, whatever the request
/// asked: a requested `public` is narrowed (publishing a private protocol's
/// next version would publish its content).
///
/// Every new version is owned by its predecessor's group, public or not:
/// the version belongs to the team that owns the protocol, not to the
/// writer. Naming another group is 403 (moving a protocol to another team is
/// a fork). Without this pin, a writer of two teams could take a public
/// protocol's only next-version slot (one successor per version) with a
/// `group` row in the other team: the owning team could neither see it nor
/// supersede its own protocol, and its refused supersede would disclose that
/// a hidden successor exists. A new version of a `public` protocol takes the
/// requested visibility. The database keeps the rule for a `group`
/// predecessor (5052), also when it was narrowed after this read; for a
/// `public` one its guard only fills a missing pair, and the owner is enforced
/// here.
pub async fn protocol_ownership(
    conn: &mut PgConnection,
    viewer: &Viewer,
    supersedes: Option<Uuid>,
    requested_group: Option<Uuid>,
    visibility: Visibility,
) -> Result<Ownership, ApiError> {
    if let Some(prev) = supersedes {
        let prior = ProtocolRepository::get_readable(&mut *conn, prev, viewer).await?;
        if !ProtocolRepository::writable_by(&mut *conn, prev, viewer).await? {
            return Err(ApiError::Forbidden(
                "superseding a protocol needs write access to its owner group; publish a new protocol (a fork) instead"
                    .into(),
            ));
        }
        let group = prior
            .owner_group_id
            .ok_or_else(|| ApiError::NotFound(format!("protocol {prev} not found")))?;
        if requested_group.is_some_and(|g| g != group) {
            return Err(ApiError::Forbidden(
                "a new version of a protocol is owned by its predecessor's group; publish a new protocol (a fork) to place it elsewhere"
                    .into(),
            ));
        }
        let visibility = if prior.visibility == Some(Visibility::Public) {
            visibility
        } else {
            Visibility::Group
        };
        return Ok(Ownership::new(group, visibility));
    }
    root_ownership(conn, viewer, requested_group, visibility).await
}

/// The pair of a countersignature of a claim with the given pair. A PUBLIC
/// claim's attestation is `public`: owned by the claim's team when the caller
/// may write in that team, and otherwise (a claim owned by a personal group,
/// or by a team the caller may not write in) by the caller's default group. A
/// GROUP claim's attestation is `('group', <the claim's group>)`, and the
/// caller must be able to write that group (403 otherwise). The caller is the
/// recording principal, not the signer; both stay on the row
/// (`countersigned_by`, `signer_id`) whoever owns it. The caller has already
/// established that it can read the claim.
pub async fn countersign_ownership(
    conn: &mut PgConnection,
    viewer: &Viewer,
    claim_visibility: &str,
    claim_owner: Uuid,
) -> Result<Ownership, ApiError> {
    if claim_visibility == "public" {
        if is_writable_team(conn, viewer, claim_owner).await? {
            return Ok(Ownership::new(claim_owner, Visibility::Public));
        }
        return root_ownership(conn, viewer, None, Visibility::Public).await;
    }
    if !viewer.writable_groups().contains(&claim_owner) {
        return Err(ApiError::Forbidden(
            "countersigning a group claim needs write access to the claim's group".into(),
        ));
    }
    Ok(Ownership::group(claim_owner))
}

/// The STRICT Ed25519 check every countersignature path uses: the key must
/// decode to a curve point that is not of small order (a "weak" key: any
/// signature with a small-order `R` and `s = 0` verifies against it under the
/// cofactorless check), and the signature must pass
/// `VerifyingKey::verify_strict` (which also refuses a small-order `R` and a
/// non-canonical `s`). An honest signature passes both.
pub fn verify_ed25519_strict(key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let Ok(vk) = ed25519_dalek::VerifyingKey::from_bytes(key) else {
        return false;
    };
    if vk.is_weak() {
        return false;
    }
    vk.verify_strict(message, &ed25519_dalek::Signature::from_bytes(signature))
        .is_ok()
}

/// Verify a version-2 countersignature: the Ed25519 signature over
/// `claim_id|signer_id|meaning|content` must STRICTLY verify
/// ([`verify_ed25519_strict`]) against `signer_id`'s REGISTERED signing key
/// (`key_kind = 'ed25519'`; a `derived` placeholder has no holder). A
/// request-supplied key, if any, must equal it. Returns the content hash to
/// store.
pub async fn verify_countersignature(
    conn: &mut PgConnection,
    claim_id: Uuid,
    signer_id: Uuid,
    meaning: &str,
    content: &str,
    signature: &[u8; 64],
    supplied_key: Option<&[u8; 32]>,
) -> Result<[u8; 32], ApiError> {
    let key = episcience_db::KernelClaimRepository::agent_public_key(conn, signer_id)
        .await?
        .ok_or_else(|| {
            ApiError::Validation(format!(
                "signer {signer_id} is not an agent with a registered signing key"
            ))
        })?;
    let key: [u8; 32] = key.as_slice().try_into().map_err(|_| {
        ApiError::Validation("the signer's registered key is not an Ed25519 key".into())
    })?;
    if supplied_key.is_some_and(|k| *k != key) {
        return Err(ApiError::Validation(
            "public_key_hex is not the signer's registered key".into(),
        ));
    }
    let canonical = format!("{claim_id}|{signer_id}|{meaning}|{content}");
    if !verify_ed25519_strict(&key, canonical.as_bytes(), signature) {
        return Err(ApiError::Validation(
            "Ed25519 signature verification failed".into(),
        ));
    }
    Ok(epigraph_crypto::ContentHasher::hash(canonical.as_bytes()))
}
