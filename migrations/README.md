# EpiScience migrations

EpiScience's schema sits on top of the EpiGraph kernel's. The two schemas have
**separate ledgers**:

| Ledger | Written by | Holds |
|---|---|---|
| `public._sqlx_migrations` | the kernel's `epigraph-migrate` only | kernel versions (the pinned rev's set) |
| `episcience_meta._sqlx_migrations` | `episcience-migrate` only | EpiScience versions (5032 and up) |

The kernel's migrator refuses a database whose ledger holds a version it does
not embed, so an EpiScience version must never reach `public._sqlx_migrations`.
`episcience-migrate` connects with `search_path = episcience_meta`; sqlx names
its ledger table unqualified, so it lands in `episcience_meta`. For the same
reason every object an EpiScience migration creates or references is
`public.`-qualified.

## Layout

- `5032_legacy_baseline.sql` — the 14 EpiScience tables, consolidated (see its
  header for what it excludes and why). The first version of the ledger.
- `5032_legacy_baseline.fingerprint` — the canonical fingerprint of those
  tables. `episcience-migrate adopt-baseline` records 5032 on a legacy
  database only when its live tables match this file exactly.
- `5033_kernel_contract_v1.sql` — tenancy contract v1
  (`docs/tenancy-contract.md`): asserts the kernel objects EpiScience relies
  on, creates `public.episcience_assert_kernel_contract(int)`,
  `public.episcience_session_is_privileged()` and the NOLOGIN roles
  `episcience_rw`, `episcience_queue`, `episcience_maint_ops`.
- `5034_tenancy_columns_expand.sql` — tenancy columns, EXPAND step: the
  nullable ownership pair (`owner_group_id`, `visibility`) on the 12 tenancy
  tables, `synthesis_jobs.principal_id`, `syntheses.staleness_checked_at`,
  `synthesis_provo_edges.deferred_reason`,
  `countersignatures.countersigned_by`, the kernel maintenance role's table
  privileges, and the two one-shot maintenance-owned definers
  `episcience_maint_backfill_owners(principal, apply)` /
  `episcience_maint_backfill_reverse(manifest)` (EXECUTE: `episcience_maint_ops`
  only). Nothing is enforced yet.
- `5035_tenancy_columns_contract.sql` — tenancy columns, CONTRACT step: legacy
  `private`/`shared` become `group`; derived rows take their parent's pair;
  an ownerless root refuses the migration (run the re-own first); the pair
  becomes mandatory (`public`/`group`, no world or seed owner); the row guards
  (all SECURITY INVOKER): `tenancy_10_require` / `_inherit`,
  `tenancy_15_author`, `tenancy_20_claim_guard` / `_principal`,
  `tenancy_30_owner_immutable` / `_derived_pinned`,
  `tenancy_40_widening_guard` (interlock `episcience.allow_widen` + every
  input public), `tenancy_45_publish_rule`; and the one DEFINER,
  `tenancy_90_propagate` (a parent's pair reaches every child). Undo:
  `docs/runbooks/5035-undo.sql` (compensating, never a migration).
- `5036_row_security.sql`, `5037_queue_and_maintenance_definers.sql` — row
  security, the policies and the grant matrix; the queue, worklist, chain-head
  and sweep definers (`docs/tenancy-contract.md`). Undo:
  `docs/runbooks/e1e-undo.sql`.
- `5038_countersignature_hash_guard.sql` — the insert-time refusal of a
  countersignature without its link hash from a non-privileged session (the
  worker split's first application login can write that table).
- `5039_sweep_blocked_detector.sql` — `episcience_maint_unpublishable_public()`,
  the definer `episcience-maint tick` alerts from (the rows the narrowing sweep
  could not narrow). Undo of both: `docs/runbooks/e1f-undo.sql`.
- `5040_detach_shared_evidence_trigger.sql` — drops the legacy
  `edges_shared_evidence` trigger on the kernel's `edges` table and its
  function `create_shared_evidence_factor()` (created by the hand-applied
  `001_initial_schema.sql`, never by the kernel); a no-op on a database built
  from the baseline, which never had them. The migration lint's only
  kernel-object allowlist. Undo (operator request only; it un-records 5040 and
  does not restore the trigger): `docs/runbooks/5040-undo.sql`.
- `5041_syntheses_skill_wiki_article.sql` — widens the
  `syntheses_skill_name_known` CHECK to the `wiki_article` skill (wiki Phase
  B). Every registered skill must be accepted by this CHECK:
  `crates/episcience-db/tests/synthesis_repo_test.rs` loops over
  `episcience_core::synthesis::skills::registered_names()` and fails otherwise,
  so a new skill ships with its own widening migration. Undo (operator
  request only; the step before `5040-undo.sql`):
  `docs/runbooks/5041-undo.sql`.
- `5042_wiki_article_columns.sql` — `syntheses.seed_theme_id` (the theme a
  wiki article was seeded from; provenance only, no FK) and
  `syntheses.wiki_key` (the page key, `episcience_core::wiki::WikiKey::as_slug`),
  their shape and pair CHECKs, and the partial page index the wiki registry
  reads (wiki Phase B). Undo (operator request only; drops the page keys; the
  step before `5041-undo.sql`): `docs/runbooks/5042-undo.sql`.
- `5043_external_blobs.sql` — registered external blobs on `blobs`:
  `storage` (`local` | `external`), `location_uri` (set exactly for
  `external`), `hash_algorithm` (`blake3` | `sha256`; a local blob is always
  `blake3`), `is_manifest`, and the latest in-place verification
  (`verify_status` `ok` | `mismatch` | `unreachable`, `last_verified_at`,
  `last_verified_by`, `last_observed_hash`), with nine CHECKs that keep the
  record consistent (an `ok` observation equals `content_hash`, a `mismatch`
  differs from it). No row changes. Undo (operator request only; refuses while
  an external blob exists, and first in a session that cannot see every
  `blobs` row; the step before `5042-undo.sql`):
  `docs/runbooks/5043-undo.sql`.
- `5045_blob_claims.sql` — the table `blob_claims`: a typed link
  (`illustrates` | `is_figure_for` | `data_for`) from a stored file to an
  existing kernel claim, with the figure label, the page and bounding box or
  URL it was taken from and the source bytes' SHA-256. A link's tenancy pair is
  its blob's; a group claim takes a file only from a group blob of its own
  group. Adds the propagation trigger on `blobs` that keeps links on their
  blob's pair. (5044 is reserved for another change.) No existing row changes.
  Undo (operator request only; refuses while a link exists; the step before
  `5043-undo.sql`): `docs/runbooks/5045-undo.sql`.
- `5046_queue_defer.sql` — the queue definer `episcience_queue_defer`: a
  running job back to the queue with its attempt returned, for a usage limit or
  a model outage. No existing row changes. Undo (operator request only; the
  step before `5045-undo.sql`): `docs/runbooks/5046-undo.sql`.
- `5047_queue_leases.sql` — a queue claim is a lease with a token (three
  nullable columns, the mark `failure_unannounced` and two indexes on
  `synthesis_jobs`); the queue definers are replaced and take the token;
  `episcience_queue_renew`, `_hold` and `_take_failure` are new. The claim takes
  principals in turn and holds a job while a prerequisite's job is open; a job
  that ends `failed` marks an unfinished synthesis failed. The earlier worker
  claims nothing after it. No existing row changes. Undo (operator request
  only; the step before `5046-undo.sql`): `docs/runbooks/5047-undo.sql`.
- `5048_deleted_synthesis_keeps_text.sql` — `syntheses_check` and
  `syntheses_check1` accept a `deleted` row that kept its narrative and
  completion time, so a completed synthesis can be soft-deleted; every other
  status keeps the 5032 rule. No row changes. Undo (operator request only;
  refuses while a deleted synthesis carries its text; the step before
  `5047-undo.sql`): `docs/runbooks/5048-undo.sql`.
- `5050_derived_rows_follow_parent.sql` — the insert guards of 5035 read the
  parent whose pair they copy `FOR SHARE`, so an insert and a change of its
  parent wait for each other; `episcience_derived_pair_mismatches()` (INVOKER)
  counts the derived rows whose pair is not their parent's; the narrowing sweep
  also narrows those left public under a group parent, and `verify` refuses
  while any row differs. No row changes in the migration. (5049 is
  unused.) Undo (operator request only; the step before
  `5048-undo.sql`): `docs/runbooks/5050-undo.sql`.
- `5051_attach_waits_for_its_parent.sql` — a row attached to a synthesis,
  sample or claim the writer can read but not write locks it too
  (`episcience_lock_readable`, a definer the insert guards call), so the attach
  and a change of that parent wait for each other. No row changes in the
  migration. Undo (operator request only; the step before `5050-undo.sql`):
  `docs/runbooks/5051-undo.sql`.
- `5052_protocol_versions_follow_predecessor.sql` — a protocol version follows
  the visibility of the version it supersedes: the insert guard reads that
  version `FOR SHARE`, stores a version of a `group` protocol as `group` and
  refuses another group for it; the narrowing sweep narrows the public versions
  of a `group` protocol, the whole chain in one pass, each in its own group, and
  `verify` refuses while one is public. No row changes in the migration: run
  `episcience-maint tick` between `run` and `verify`. Undo (operator request
  only; the step before `5051-undo.sql`): `docs/runbooks/5052-undo.sql`.
- `5054_worklist_live_memberships.sql` — tenancy contract v2 (C20, the kernel's
  `epigraph_live_memberships_unbound`, kernel migration 236), and the owner
  worklist names a synthesis when its job principal is a live writer of the
  owner group by that function, members through a role included. No row changes.
  (5053 is reserved for another change.) Undo (operator request only; the step
  before `5052-undo.sql`): `docs/runbooks/5054-undo.sql`.
- `5056_kernel_contract_v3.sql` — tenancy contract v3: the assertion function
  also accepts version 3, which holds every v2 item and adds the kernel's
  `workflows` (C16) and `experiments` (C18). On them: `protocols.workflow_id`
  (optional; the protocol goes with its workflow and is never visible beyond
  it; `supersedes` is held by triggers instead of a foreign key), and
  `run_samples`, the samples a run
  consumed, produced or measured, with row security, the guards and the
  propagation of the other links. No row changes. Undo (operator request only;
  the step before `5054-undo.sql`): `docs/runbooks/5056-undo.sql`.
- `5057_kernel_contract_v4.sql` — tenancy contract v4: the assertion function
  also accepts version 4, which holds every v3 item and adds what the two links
  of 5056 ask of the kernel besides: row security on `workflows` and `claims`,
  two column types, and the privileges on `claims`. A protocol's id never
  changes and is not given to another protocol while a version names it, and a
  protocol is written, and deleted by itself, only in a READ COMMITTED
  transaction. A protocol names only a workflow of its own group, a public one
  too; `docs/runbooks/5057-protocol-owners.sql` lists older ones that do not.
  A workflow's delete takes those as well.
  No row changes. Undo (operator request only; the step before
  `5056-undo.sql`): `docs/runbooks/5057-undo.sql`.
- `5058_protocol_widening_guard.sql` — `tenancy_40_widening_guard` on
  `protocols` too: a `group` protocol becomes `public` only with the interlock
  and when the protocol it supersedes is public. The queue claim ends a job whose
  last attempt recorded no result with reasons that say so. No row changes. Undo
  (operator request only; the step before `5057-undo.sql`):
  `docs/runbooks/5058-undo.sql`.
- `5059_widening_inputs_locked.sql` — `tenancy_40_widening_guard` on `blobs` too:
  a `group` blob becomes `public` only with the interlock, and a blob of a sample
  only when the sample is public. The guard now locks the rows it judges by (the
  parent and the prerequisites of a synthesis, the parent of a sample, the
  predecessor of a protocol, the sample of a blob) without waiting: while one of
  them is being changed the widening is refused with `55P03`, and can be repeated.
  No row changes. Undo (operator request only; the step before `5058-undo.sql`):
  `docs/runbooks/5059-undo.sql`.
- `legacy/` — the hand-applied history (`001_initial_schema.sql`,
  `5000`-`5026`, `synthesis/5011`-`5032`). Kept for reference; run by nothing.
  sqlx's resolver reads only the top level of this directory.

## Version ranges

- `5032` — the legacy baseline.
- `5033` and up — the E1 tenancy series (contract, ownership columns, RLS,
  definers, cleanup). New migrations take the next free number.

## Rules for every migration from 5033 on

Checked by `crates/episcience-db/tests/migration_lint.rs` (no database):

- the first statement is `SELECT public.episcience_assert_kernel_contract(1);`
  (5033 itself opens with the same checks inline; a file after 5054 may open
  with version 2, one after 5056 with version 3, and one after 5057 with
  version 4; no earlier file asserts them). A migration that uses an item of a later version asserts that version
  first;
- the assertion function is only ever extended: a replacement keeps the
  previous header and checks, adds its own after them, has no exception
  handler, and nothing alters or drops the function;
- no `E'…'` or `U&'…'` literal;
- no session `search_path` change; every function is created with
  `SET search_path = public, pg_temp`;
- every object is `public.`-qualified (the migrator's `search_path` is
  `episcience_meta`); function bodies may use unqualified names (their
  `search_path` is pinned);
- no DDL, DML or grant on a kernel table, and only `public.episcience_*`
  functions (one allowlisted detach excepted), in top-level statements, DO
  blocks, function bodies and dynamic SQL; object lists are read in full; a
  function body may INSERT into `public.security_events` (audit rows) and
  nothing else on a kernel table; an index may be altered or dropped only if a
  migration here created it;
- no role DDL, membership grant/revoke or role switch (5033's NOLOGIN roles
  excepted; `set_config('role' | 'session_authorization', …)` included, also
  inside dynamic SQL, and `set_config` always names its setting with a plain
  literal), and no schema-, database- or cluster-level statement;
- `EXECUTE` runs only a literal, or a `format()` literal using `%I` / `%L`
  only, followed by nothing but the end of the statement, `INTO` or `USING`:
  never a variable, a concatenation (also after the `format(…)` call) or a
  second literal. Write one explicit statement per table rather than a loop
  over names: `format('ALTER TABLE public.%I …', t)` is read as a write to
  `public.%I` and refused;
- no string literal is continued by an adjacent literal (`'a'` newline `'b'`,
  which SQL joins into one string), anywhere;
- names are read with whitespace around the schema dot removed, and `UPDATE`
  with its whole grammar (`ONLY`, `*`, a bare or quoted alias);
- every kernel `epigraph_*` name is a contract-v1 name, or a contract-v2 name
  after a statement of the same file that asserts version 2 or 3 (or in the
  assertion function itself), except an
  `epigraph_`-prefixed column a migration here declared on an EpiScience table
  (such as `synthesis_provo_edges.epigraph_edge_id`), used as a column (not
  called, not as a role); no kernel `epigraph.*` setting; none of the listed
  excluded kernel objects;
- the kernel ledger is never written; no `ON ALL … IN SCHEMA`, no
  `ALTER DEFAULT PRIVILEGES`; no uuid literal other than the world and seed
  sentinels.
- from 5036 on, the second statement is `SET LOCAL lock_timeout = '<n>s'`
  (these migrations lock tables the running service uses; a busy table makes
  the migration give up, nothing applied, instead of queueing the service);
- a migration that creates a table repeats 5036's REVOKE for it (the
  kernel's default privileges give every new `public` table to the kernel
  application role) and adds it to the tenancy model; ratchets R1
  (`tenancy_coverage.rs`) and R4 (`privilege_matrix.rs`) fail otherwise.
- a migration that adds, drops or changes a trigger on an EpiScience table updates
  `tenancy_triggers.fingerprint` in the same change, and one that defines a function
  writes `CREATE [OR REPLACE] FUNCTION public.episcience_… AS $fn$…$fn$;` in full:
  `verify` compares both with the database (`tests/definers.rs` fails otherwise).
- `5027` is permanently vacant: a top-level 5027 would sort before the
  consolidated baseline that creates the tables it would touch, and below the
  legacy 5028-5032 already applied by hand on legacy databases.

## Running

```sh
# Fresh database whose kernel schema was built by `epigraph-migrate`:
EPISCIENCE_MIGRATION_DATABASE_URL=... episcience-migrate run

# An expand step before its data step: apply up to one version only.
EPISCIENCE_MIGRATION_DATABASE_URL=... episcience-migrate run --to 5034

# Legacy database (tables built by the hand-applied files): record 5032 without running it.
EPISCIENCE_MIGRATION_DATABASE_URL=... episcience-migrate adopt-baseline

episcience-migrate status

# After run: ledger complete and consistent, kernel ledger isolated, tenancy
# contract v4 holds, and (from 5036) the tenancy catalog matches the model:
# the closed definer set, row security enabled and forced, the exact grant
# matrix, the exact policy set and its shapes, the principal guard on every
# tenancy table, every tenancy trigger and episcience function as the
# migrations define it, no sentinel-owned row, every derived row in its
# parent's pair. Non-zero exit = do not deploy.
episcience-migrate verify
```

An applied (or adopted) version is frozen: sqlx records the checksum of the file
it ran or adopted, and a later `run` refuses a database whose recorded checksum
no longer matches the embedded file. Never edit a migration that has been
recorded anywhere; change the schema with a new version.

`episcience-migrate` reads only `EPISCIENCE_MIGRATION_DATABASE_URL` and refuses
to start while `DATABASE_URL` is set. The kernel schema is never built from this
repository: tests and CI run the kernel's own `epigraph-migrate` at the pinned
rev (`scripts/e1-test-db.sh`).
