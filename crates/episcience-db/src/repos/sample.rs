use chrono::Utc;
use epigraph_core::{AgentId, Claim, ClaimId, Evidence, EvidenceType, TenancyDecl, TruthValue};
use epigraph_crypto::{ContentHasher, SignedEntity};
use epigraph_db::{ClaimRepository, EvidenceEdge, EvidenceRepository, Viewer};
use episcience_core::{Ownership, Quantity, Sample, SampleStatus, SampleType, Visibility};
use sqlx::Row;
use uuid::Uuid;

use crate::errors::DbError;
use crate::signing::RecordSigner;

pub struct SampleRepository;

/// What [`SampleRepository::add_observation`] recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedObservation {
    /// The claim that states the observation (new, or reused by content).
    pub claim_id: Uuid,
    /// The signed evidence row that names its observer and sample.
    pub evidence_id: Uuid,
}

/// The columns every sample read returns (aliased `s`).
const SAMPLE_COLS: &str = "s.id, s.name, s.sample_type, s.status, s.parent_sample_id, \
     s.prepared_by, s.preparation_date, s.expiry_date, s.storage_location, \
     s.quantity_value, s.quantity_unit, s.hazard_info, s.labels, s.properties, \
     s.content_hash, s.created_at, s.updated_at, s.owner_group_id, s.visibility";

impl SampleRepository {
    /// Insert a sample. ROOT row: the caller declares its pair (`owner`); the
    /// author is `prepared_by` (the calling principal). A child of a `group`
    /// sample must be `('group', <the parent's owner>)`; the caller computes
    /// that (see the samples route) and the database refuses anything else.
    #[allow(clippy::too_many_arguments)]
    pub async fn create<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        name: &str,
        sample_type: SampleType,
        prepared_by: Uuid,
        parent_sample_id: Option<Uuid>,
        storage_location: Option<&str>,
        quantity: Option<&Quantity>,
        hazard_info: &serde_json::Value,
        labels: &[String],
        properties: &serde_json::Value,
        content_hash: &[u8],
        owner: Ownership,
    ) -> Result<Sample, DbError> {
        let id = Uuid::now_v7();
        let now = Utc::now();
        let (q_val, q_unit) = match quantity {
            Some(q) => (Some(q.value), Some(q.unit.as_str())),
            None => (None, None),
        };

        let row = sqlx::query(&format!(
            r#"
            INSERT INTO samples AS s (id, name, sample_type, status, parent_sample_id,
                prepared_by, preparation_date, storage_location,
                quantity_value, quantity_unit, hazard_info, labels, properties,
                content_hash, created_at, updated_at, owner_group_id, visibility)
            VALUES ($1, $2, $3, 'prepared', $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $6, $6, $14, $15)
            RETURNING {SAMPLE_COLS}
            "#
        ))
        .bind(id)
        .bind(name)
        .bind(sample_type.as_str())
        .bind(parent_sample_id)
        .bind(prepared_by)
        .bind(now)
        .bind(storage_location)
        .bind(q_val)
        .bind(q_unit)
        .bind(hazard_info)
        .bind(labels)
        .bind(properties)
        .bind(content_hash)
        .bind(owner.owner_group_id)
        .bind(owner.visibility.as_str())
        .fetch_one(executor)
        .await?;

        row_to_sample(&row)
    }

    /// The sample, UNFILTERED (internal use; request handlers use
    /// [`Self::get_readable`]).
    pub async fn get_by_id<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
    ) -> Result<Sample, DbError> {
        let row = sqlx::query(&format!(
            "SELECT {SAMPLE_COLS} FROM samples s WHERE s.id = $1"
        ))
        .bind(id)
        .fetch_optional(executor)
        .await?
        .ok_or_else(|| DbError::NotFound {
            entity: "sample".into(),
            id: id.to_string(),
        })?;

        row_to_sample(&row)
    }

    /// The sample if `viewer` can read it; an invisible sample is reported
    /// exactly like a missing one.
    pub async fn get_readable<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        viewer: &Viewer,
    ) -> Result<Sample, DbError> {
        let sql = viewer.splice(
            &format!("SELECT {SAMPLE_COLS} FROM samples s WHERE s.id = $1 /* {{VISIBILITY:s}} */"),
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
                entity: "sample".into(),
                id: id.to_string(),
            })?;
        row_to_sample(&row)
    }

    /// The sample, only when `viewer` may EDIT it (it is owned by one of the
    /// viewer's writable groups).
    ///
    /// A sample the viewer cannot edit is reported exactly like a missing one
    /// (`DbError::NotFound`), so a caller learns nothing it may not act on.
    /// Used by every write that targets an existing sample (status change,
    /// observation, blob attachment, child sample).
    pub async fn get_writable<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        viewer: &Viewer,
    ) -> Result<Sample, DbError> {
        let sql = viewer.splice_write(
            &format!("SELECT {SAMPLE_COLS} FROM samples s WHERE s.id = $1 /* {{WRITABLE:s}} */"),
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
                entity: "sample".into(),
                id: id.to_string(),
            })?;
        row_to_sample(&row)
    }

    /// Samples `viewer` can read, newest first.
    pub async fn list<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        viewer: &Viewer,
        status: Option<&str>,
        sample_type: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Sample>, DbError> {
        let sql = viewer.splice(
            &format!(
                "SELECT {SAMPLE_COLS} FROM samples s
                  WHERE ($1::text IS NULL OR s.status = $1)
                    AND ($2::text IS NULL OR s.sample_type = $2)
                    /* {{VISIBILITY:s}} */
                  ORDER BY s.created_at DESC
                  LIMIT $3 OFFSET $4"
            ),
            5,
        );
        let mut q = sqlx::query(&sql)
            .bind(status)
            .bind(sample_type)
            .bind(limit)
            .bind(offset);
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        let rows = q.fetch_all(executor).await?;
        rows.iter().map(row_to_sample).collect()
    }

    /// Change the status of a sample `viewer` may edit from `expected` (the
    /// status the caller checked the transition against) to `new_status`:
    /// `NotFound` when it is absent or not writable, `Conflict` when its status
    /// is no longer `expected`. The check and the write are one statement, so
    /// of two concurrent changes from the same status only one is applied.
    pub async fn update_status_as(
        conn: &mut sqlx::PgConnection,
        id: Uuid,
        expected: SampleStatus,
        new_status: SampleStatus,
        viewer: &Viewer,
    ) -> Result<Sample, DbError> {
        let sql = viewer.splice_write(
            &format!(
                "UPDATE samples s SET status = $2, updated_at = NOW()
                  WHERE s.id = $1 AND s.status = $3 /* {{WRITABLE:s}} */
                  RETURNING {SAMPLE_COLS}"
            ),
            4,
        );
        let mut q = sqlx::query(&sql)
            .bind(id)
            .bind(new_status.as_str())
            .bind(expected.as_str());
        if let Some(groups) = viewer.writable_bind() {
            q = q.bind(groups);
        }
        let changed = q.fetch_optional(&mut *conn).await?;
        if changed.is_none() {
            // Absent or not writable is `NotFound`, raised here.
            Self::get_writable(&mut *conn, id, viewer).await?;
        }
        let row = changed.ok_or_else(|| {
            DbError::Conflict(format!(
                "the status of sample {id} is no longer {expected}: read it again"
            ))
        })?;
        row_to_sample(&row)
    }

    /// Attach an existing claim to a sample. DERIVED row: its pair is the
    /// sample's, set by the database. Idempotent (`ON CONFLICT DO NOTHING`).
    pub async fn link_claim<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        sample_id: Uuid,
        claim_id: Uuid,
        relationship: &str,
    ) -> Result<(), DbError> {
        sqlx::query(
            r#"
            INSERT INTO sample_claims (sample_id, claim_id, relationship)
            VALUES ($1, $2, $3)
            ON CONFLICT (sample_id, claim_id) DO NOTHING
            "#,
        )
        .bind(sample_id)
        .bind(claim_id)
        .bind(relationship)
        .execute(executor)
        .await?;
        Ok(())
    }

    /// Record an observation of a sample, in one transaction: the KERNEL claim
    /// that states it, one `observation` evidence row that says who observed
    /// what on which sample, the evidence's `supports` edge, and the
    /// `sample_claims` link. The claim's author is `agent_id`; the claim, the
    /// evidence and the edge are signed by `signer`.
    ///
    /// `decl` is the caller's: the sample's own pair when the sample is
    /// `group` (the observation is as private as the sample), otherwise
    /// `public`, owned by the sample's team or by the author's default group
    /// (`observation_decl` in `episcience-api` decides). A claim with the same
    /// content is reused only at that tenancy: a public one for a public
    /// observation, one of the same group for a group observation. (Evidence
    /// takes its claim's visibility, so evidence naming a group sample must
    /// never land on a public claim.) A reused claim is left as it is, unsigned
    /// if it was written unsigned; the new evidence row is signed either way.
    ///
    /// Whoever owns that public claim, the evidence of a public observation is
    /// `decl`'s group's: the row names that group as its owner (kernel migration
    /// 554), which the kernel checks. The exception is the claim of another
    /// team the caller may write for: there the evidence is that team's.
    ///
    /// Repeating an observation (same agent, sample, relationship and content)
    /// returns the evidence row already recorded.
    ///
    /// The kernel stores no belief for this evidence: the claim keeps its
    /// neutral 0.5 until something bears on it.
    ///
    /// # Errors
    /// [`DbError::TenancyRefused`] when the claim may not attach to the
    /// sample; [`DbError::Conflict`] when the same evidence is already stored
    /// unsigned; [`DbError::Constraint`] when the kernel stored a new claim
    /// without its signature; otherwise the failing statement's error. Nothing
    /// is written on any error.
    pub async fn add_observation(
        conn: &mut sqlx::PgConnection,
        sample_id: Uuid,
        agent_id: Uuid,
        content: &str,
        relationship: &str,
        decl: TenancyDecl,
        signer: &RecordSigner,
    ) -> Result<RecordedObservation, DbError> {
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        let claim_id = Self::observation_claim(&mut tx, agent_id, content, decl, signer).await?;

        // The claim-attach rule (the 5035 guard's, applied here as well so it
        // holds before that guard exists): a claim attaches only if it is
        // public, or owned by the sample's group while the sample is `group`.
        // The kernel answers a public declaration with a public claim only, so
        // this check and the guard hold should it ever do otherwise. A refused
        // link writes nothing and returns no id, with the guard's own words.
        let (claim_vis, claim_owner): (String, Option<Uuid>) =
            sqlx::query_as("SELECT visibility::text, owner_group_id FROM claims WHERE id = $1")
                .bind(claim_id)
                .fetch_one(&mut *tx)
                .await?;
        if claim_vis != "public" {
            let (sample_owner, sample_vis): (Option<Uuid>, Option<String>) = sqlx::query_as(
                "SELECT owner_group_id, visibility::text FROM samples WHERE id = $1",
            )
            .bind(sample_id)
            .fetch_one(&mut *tx)
            .await?;
            if claim_owner.is_none() || claim_owner != sample_owner {
                return Err(DbError::TenancyRefused(
                    "a group claim attaches only to a row owned by the claim's group".into(),
                ));
            }
            if sample_vis.as_deref() != Some("group") {
                return Err(DbError::TenancyRefused(
                    "a public sample attaches public claims only".into(),
                ));
            }
        }

        let owner = Self::evidence_owner(decl);
        let evidence_id = Self::observation_evidence(
            &mut tx,
            claim_id,
            sample_id,
            agent_id,
            content,
            relationship,
            owner,
            signer,
        )
        .await?;
        Self::link_claim(&mut *tx, sample_id, claim_id, relationship).await?;

        tx.commit().await?;
        Ok(RecordedObservation {
            claim_id,
            evidence_id,
        })
    }

    /// The claim an observation states: one already stored with this content
    /// at `decl`'s tenancy (a current one first), else a new signed one.
    async fn observation_claim(
        conn: &mut sqlx::PgConnection,
        agent_id: Uuid,
        content: &str,
        decl: TenancyDecl,
        signer: &RecordSigner,
    ) -> Result<Uuid, DbError> {
        let digest = ContentHasher::hash(content.as_bytes());
        let is_public = decl.visibility_bind() == Some("public");
        // The lock every kernel claim writer takes before its deciding find.
        ClaimRepository::lock_content_hash_agent(&mut *conn, &digest, agent_id)
            .await
            .map_err(DbError::Kernel)?;
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM claims \
              WHERE content_hash = $1 AND visibility::text = $2 \
                AND ($2 = 'public' OR owner_group_id = $3) \
              ORDER BY COALESCE(is_current, true) DESC, created_at, id \
              LIMIT 1",
        )
        .bind(&digest[..])
        .bind(decl.visibility_bind())
        .bind(decl.owner_group_bind())
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(id) = existing {
            return Ok(id);
        }

        let mut claim = Claim::new(
            content.to_string(),
            AgentId::from_uuid(agent_id),
            signer.public_key(),
            TruthValue::new(0.5).map_err(|e| DbError::Constraint(format!("truth value: {e}")))?,
        );
        claim.content_hash = digest;
        claim.signature = Some(signer.sign(SignedEntity::Claim, &digest));
        let signer_id = Some(signer.agent_id());
        // `create_strict_signed` never answers with another tenancy's claim.
        let (stored, created) = if is_public {
            // No paper asserts an observation.
            ClaimRepository::create_signed_reporting_conn(&mut *conn, &claim, decl, signer_id, None)
                .await
        } else {
            ClaimRepository::create_strict_signed(&mut *conn, &claim, decl, signer_id)
                .await
                .map(|c| (c, true))
        }
        .map_err(DbError::Kernel)?;
        let id: Uuid = stored.id.into();

        // The kernel stores a signature it cannot verify as NULL, silently.
        if created {
            let signed: bool =
                sqlx::query_scalar("SELECT signature IS NOT NULL FROM claims WHERE id = $1")
                    .bind(id)
                    .fetch_one(&mut *conn)
                    .await?;
            if !signed {
                return Err(DbError::Constraint(
                    "the kernel stored the observation claim without its signature".into(),
                ));
            }
        }
        Ok(id)
    }

    /// The owner group an observation's evidence names: `decl`'s, for a public
    /// observation. `None` names nobody: a group observation's claim is already
    /// that group's.
    fn evidence_owner(decl: TenancyDecl) -> Option<Uuid> {
        if decl.visibility_bind() != Some("public") {
            return None;
        }
        decl.owner_group_bind()
    }

    /// The signed evidence row of an observation, or the identical one already
    /// recorded. Its text is the canonical JSON of the whole statement, so the
    /// signature covers the sample and the observer, not the prose alone.
    /// `owner` is the group the row names as its owner, if any.
    #[allow(clippy::too_many_arguments)]
    async fn observation_evidence(
        conn: &mut sqlx::PgConnection,
        claim_id: Uuid,
        sample_id: Uuid,
        agent_id: Uuid,
        content: &str,
        relationship: &str,
        owner: Option<Uuid>,
        signer: &RecordSigner,
    ) -> Result<Uuid, DbError> {
        let body = epigraph_crypto::to_canonical_json(&serde_json::json!({
            "type": "episcience.observation.v1",
            "sample_id": sample_id,
            "observed_by": agent_id,
            "relationship": relationship,
            "content": content,
        }))
        .map_err(|e| DbError::Serialization(format!("observation evidence: {e}")))?;
        let digest = ContentHasher::hash(body.as_bytes());
        // `Evidence::agent_id` is stored as `evidence.signer_id`.
        let mut evidence = Evidence::new(
            AgentId::from_uuid(signer.agent_id()),
            signer.public_key(),
            digest,
            EvidenceType::Observation {
                // The time of recording: the request carries no bench time.
                observed_at: chrono::Utc::now(),
                method: relationship.to_string(),
                location: None,
            },
            Some(body),
            ClaimId::from_uuid(claim_id),
        );
        evidence.signature = Some(signer.sign(SignedEntity::Evidence, &digest));

        let owner = match owner {
            Some(g) if Self::claim_is_another_writable_teams(&mut *conn, claim_id, g).await? => {
                None
            }
            named => named,
        };

        let edge = EvidenceEdge::supports(Some(signer.edge_key()));
        let stored = match owner {
            Some(group) => {
                EvidenceRepository::create_for_owner(&mut *conn, &evidence, None, group, edge).await
            }
            None => EvidenceRepository::create(&mut *conn, &evidence, edge).await,
        };
        match stored {
            Ok(stored) => Ok(stored.id.into()),
            Err(epigraph_db::DbError::DuplicateKey { .. }) => sqlx::query_scalar(
                "SELECT id FROM evidence \
                  WHERE claim_id = $1 AND content_hash = $2 AND signature IS NOT NULL \
                  ORDER BY created_at, id LIMIT 1",
            )
            .bind(claim_id)
            .bind(&digest[..])
            .fetch_optional(&mut *conn)
            .await?
            // The kernel refuses a second row whether or not the first one is
            // signed; an unsigned one is not passed off as this observation.
            .ok_or_else(|| {
                DbError::Conflict(
                    "this observation is already stored without a signature, so it cannot be \
                     recorded again"
                        .into(),
                )
            }),
            Err(e) => Err(DbError::Kernel(e)),
        }
    }

    /// Whether the claim is owned by a group other than `named` that the
    /// session may write and that is nobody's personal group. The kernel keeps
    /// evidence on such a claim with the claim's group: it refuses another
    /// name there, and gives a row that names nobody to that group.
    ///
    /// The claim is read without a lock, and the kernel decides on the locked
    /// row at the insert. If the claim changes owner in between, the insert is
    /// refused and nothing is written, or, if nobody was named, the row can go to
    /// the observer's personal group.
    ///
    /// The kernel also counts the teams an operated agent's human writes for;
    /// this check does not. No such agent gets here
    /// (`EpiscienceDb::resolve_principal` refuses it); if one ever may, those
    /// teams have to count here too, or its observations on their claims are
    /// refused.
    async fn claim_is_another_writable_teams(
        conn: &mut sqlx::PgConnection,
        claim_id: Uuid,
        named: Uuid,
    ) -> Result<bool, DbError> {
        let theirs = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM claims c JOIN groups g ON g.id = c.owner_group_id \
                             WHERE c.id = $1 AND g.id <> $2 AND g.kind <> 'personal' \
                               AND g.id = ANY (public.epigraph_writable_groups()))",
        )
        .bind(claim_id)
        .bind(named)
        .fetch_one(conn)
        .await?;
        Ok(theirs)
    }
}

fn row_to_sample(row: &sqlx::postgres::PgRow) -> Result<Sample, DbError> {
    let quantity = match (
        row.get::<Option<f64>, _>("quantity_value"),
        row.get::<Option<String>, _>("quantity_unit"),
    ) {
        (Some(v), Some(u)) => Some(Quantity { value: v, unit: u }),
        _ => None,
    };

    let sample_type = row
        .get::<String, _>("sample_type")
        .parse::<SampleType>()
        .map_err(|e| DbError::Serialization(format!("invalid sample_type: {e}")))?;
    let status = row
        .get::<String, _>("status")
        .parse::<SampleStatus>()
        .map_err(|e| DbError::Serialization(format!("invalid status: {e}")))?;

    Ok(Sample {
        id: row.get("id"),
        name: row.get("name"),
        sample_type,
        status,
        parent_sample_id: row.get("parent_sample_id"),
        prepared_by: row.get("prepared_by"),
        preparation_date: row.get("preparation_date"),
        expiry_date: row.get("expiry_date"),
        storage_location: row.get("storage_location"),
        quantity,
        hazard_info: row.get("hazard_info"),
        labels: row.get("labels"),
        properties: row.get("properties"),
        content_hash: row.get("content_hash"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        owner_group_id: row
            .try_get::<Option<Uuid>, _>("owner_group_id")
            .ok()
            .flatten(),
        visibility: row
            .try_get::<Option<String>, _>("visibility")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<Visibility>().ok()),
    })
}
