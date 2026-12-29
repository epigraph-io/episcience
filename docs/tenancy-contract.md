# Tenancy contract

EpiScience's tables live in the EpiGraph kernel's database and adopt the
kernel's tenancy system (owner groups, visibility, row-level security, the
application and maintenance roles). The **tenancy contract** is the fixed,
versioned list of kernel objects EpiScience's SQL and runtime may rely on.
Nothing outside the list may be referenced; everything on it is asserted.

## Where it is asserted

| Place | What | Fails how |
|---|---|---|
| Migration 5033 | an inline check (the file's first statement) | the migration refuses, naming the first missing item; nothing of 5033 is created |
| `public.episcience_assert_kernel_contract(version)` | the same checks, created by 5033; **every later EpiScience migration calls it first**. From 5054 it knows version 2 as well, which adds C20, from 5056 version 3, which adds C16 and C18, and from 5057 version 4, which adds the rest of those two; an earlier version keeps its checks | that migration refuses, naming the item |
| Boot probe (`episcience_db::tenancy_contract::probe`) | the server and the MCP binary, right after connecting and before serving | the process exits non-zero, listing every failed item |
| `episcience-migrate verify` | the function above plus ledger consistency | non-zero exit (the deploy guard) |
| CI (`kernel_contract` tests) | all of the above against the schema the **pinned** kernel rev builds, plus a negative case per item except C1 (see the residuals register) | red build |
| Nightly canary (`.github/workflows/kernel-head-canary.yml`) | the whole test suite against the schema kernel **`main` HEAD** builds | red canary: the next pin bump would break (not a required check; it never runs on a pull request) |

The preamble and `verify` fail with `kernel contract v<N>: <item> failed: …`
(`N` is the version that added the item; `verify` asserts version 4); the boot probe fails with
`tenancy contract v4 probe failed: <item>: expected …`
(every failed item, separated by `;`).

## Version 1 (migration 5033)

All items exist at kernel migration head 110, except C15 (probe only), which
needs kernel migration 141: the boot probe therefore refuses a kernel below 141,
while the 5033 preamble and `verify` still accept head 110. "Preamble" = the 5033 check and
the assertion function; "probe" = the boot probe.

| Item | Kernel object | Why EpiScience needs it | Preamble | Probe |
|---|---|---|---|---|
| C1 | roles `epigraph_app`, `epigraph_maintenance` | the application role EpiScience runs on; the owner of its maintenance definers | yes | yes |
| C2 | `public.epigraph_bypass()`, `epigraph_definer_bypass()`, `epigraph_session_groups()`, `epigraph_writable_groups()`, `epigraph_principal_id()`, with their result types, each EXECUTE-able by `epigraph_app` | policies, row guards and the privileged-session test | yes | yes |
| C3 | `public.groups(id, kind, did_key, created_by_agent_id)`, `public.group_memberships(group_id, agent_id, role, revoked_at)` | owner groups and memberships | yes | yes |
| C4 | `public.claims(id, visibility, owner_group_id)` | claim-attach guards and visibility reads | yes | yes |
| C5 | `public.security_events(event_type, agent_id, success, details)`, INSERT by `epigraph_maintenance` | the audit rows maintenance definers append | yes | yes |
| C6 | the world and seed sentinel groups | refused as owners of EpiScience rows | yes | no (row content) |
| C7 | `public._sqlx_migrations(version, success)`, read-only: the successful head over kernel-range versions (below 5000) is >= 110, and version 110 itself is recorded as applied, so no foreign or out-of-range row can satisfy it | the kernel schema generation the contract was written against | yes | no (row content) |
| C8 | the `entity_types` registration of `synthesis` -> `syntheses`, read-only | kernel edge validation of synthesis endpoints | yes | no (row content) |
| C9 | extension `vector` in schema `public` | EpiScience's embedding columns are typed `public.vector` | yes | yes |
| C10 | `epigraph_maintenance` SELECT on `claims`, `groups`, `group_memberships` | maintenance definers read them | yes | yes |
| C11 | `epigraph_app` INSERT on `claims`, `edges`, `events` | in-process claims, PROV edges and events | yes | yes |
| C12 | `epigraph_app` EXECUTE on `epigraph_live_memberships(uuid)` and `epigraph_operator_of_author(uuid)` | viewer resolution; the operator-parity refusal | yes | yes |
| C13 | `epigraph_app` SELECT on `agents(id, public_key, display_name)`, and on `agents.key_kind` (probe only: added with the request-path switch, after 5033) | countersignature verification (only an `ed25519` key verifies), export | yes (three columns) | yes |
| C14 | `epigraph_app` USAGE on `public.events_graph_version_seq` | event publishing (a missing grant would make events vanish silently) | yes | yes |
| C15 | `epigraph_app` SELECT on `public.revoked_access_tokens` (kernel migration 141's access-token denylist; probe only, added after 5033) | both bearer gates look up every request's token `jti` there and fail closed (503) when it cannot be read, so a kernel without it would boot and refuse every authenticated request | no | yes |
| L1 | `public.syntheses.autonomy_level` (EpiScience's own legacy head) | 5033 applies on top of the 5032 baseline only | yes | yes |
| S1 | `public.episcience_assert_kernel_contract(integer)` (EpiScience's own 5033) | a binary refuses a database 5033 never reached. S1 does not tell which later migrations are applied, nor which contract versions the function knows: `episcience-migrate verify` checks both | no | yes |
| S2 | the connecting login itself: `pg_has_role(session_user, 'epigraph_app', 'USAGE')`, and its own INSERT on `claims`/`edges`/`events`, USAGE on the events sequence, EXECUTE on the C12 functions, SELECT on the C15 denylist (each passes on a MISSING object, which is the C-item's failure) | C1-C15 check what the kernel grants `epigraph_app`; a login that is not an inheriting member of it (a missing grant, or NOINHERIT) would pass them all and lose writes silently | no | yes |

C11-C14 are probed at boot as well as asserted by the preamble because each
fails silently at run time (C13's probe-only `key_kind` would fail every
countersignature on the application role). C15 is probed only: 5033 cannot
change once applied, and the item needed no new contract version because no
migration asserts it (as with `key_kind`); a binary with C15 refuses to boot on a
kernel below migration 141, or on one whose application role cannot read the
denylist, instead of answering every authenticated request 503. S2 then checks that the login the process
connected as actually holds those privileges. The probe uses only catalog reads and the
`has_*_privilege` inquiry functions, so it works on the non-superuser
application login; the three row-content items (C6-C8) are left to the
preamble, which runs as the migration owner.

## Version 2 (migration 5054)

Every item of version 1, and:

| Item | Kernel object | Why EpiScience needs it | Preamble | Probe |
|---|---|---|---|---|
| C20 | `public.epigraph_live_memberships_unbound(uuid)` returning `TABLE(group_id uuid, role text)` (kernel migration 236), EXECUTE by `epigraph_maintenance` | the owner worklist, a maintenance-owned definer, asks which groups each job principal is a live member of. The C12 function answers only for the session's own principal, and the worklist runs before one is set | yes (version 2) | yes |

The kernel grants the C20 function to no application login: only a
maintenance-owned definer calls it.

## Version 3 (migration 5056)

Every item of version 2, and the kernel objects two EpiScience rows point at.
Numbers C17 and C19 are reserved for items that wait on kernel tables.

| Item | Kernel object | Why EpiScience needs it | Assertion | Probe |
|---|---|---|---|---|
| C16 | `public.workflows(id, owner_group_id, visibility)`, `id` a `uuid` that is unique on its own; SELECT by `epigraph_app` and `epigraph_maintenance`, UPDATE by `epigraph_maintenance` (a row lock needs it) | `protocols.workflow_id`: the workflow generation a protocol presents | yes | yes |
| C18 | `public.experiments(id, hypothesis_id)`, `id` a `uuid` that is unique on its own; SELECT by `epigraph_app` and `epigraph_maintenance` | `run_samples`: the samples a run consumed, produced or measured. A run is a kernel experiment, and it is as visible as the claim it tests | yes | yes |

What EpiScience holds on its side of each:

- **A kernel delete is never blocked.** A foreign key from an EpiScience table
  to a kernel table that 5056 or a later migration adds says `ON DELETE CASCADE`
  or `ON DELETE SET NULL`, never RESTRICT or the default. Deleting a workflow
  deletes the protocols that present it, older ones of other groups included;
  deleting a run deletes its `run_samples` rows and leaves the samples.
- **`protocols.workflow_id`** is optional: a protocol that names no workflow is
  as it was. A protocol is never visible beyond its workflow: a `group`
  workflow takes only `group` protocols of its own group, and a workflow
  narrowed later hides its protocols from whoever no longer reads it. It is set
  when the protocol is written; only the migration owner may change it.
- **`protocols.supersedes`** is not a foreign key any more, so that a protocol
  can go with its workflow while a later version stays. The later version keeps
  the id it names, which its content hash covers. Triggers hold the rest: a
  version is written only over a protocol that exists, and a superseded protocol
  is deleted only with its workflow (or in one statement with its versions).
  Version 4 adds the id rules and the owner rule below.
- **`run_samples`** takes its sample's pair and follows it. A run whose
  hypothesis is a `group` claim takes only `group` samples of that claim's
  group; the links of a run whose hypothesis the reader cannot read are hidden;
  a run without a hypothesis takes no samples and shows none.

No route or tool writes either link yet. The route that will write
`workflow_id` locks the workflow before the predecessor, the order a workflow's
delete takes them in.

## Version 4 (migration 5057, `CONTRACT_VERSION = 4`)

Every item of version 3, and the rest of what the two links ask of the kernel:

| Item | Kernel object | Why EpiScience needs it | Assertion | Probe |
|---|---|---|---|---|
| C16 | `public.workflows`: row security enabled, `owner_group_id` a `uuid` | a protocol is readable only while its workflow is, which the kernel's own row security answers; the guard compares the two owners | yes | yes |
| C18 | `public.experiments.hypothesis_id` a `uuid`; `public.claims`: row security enabled, SELECT by `epigraph_app`, UPDATE by `epigraph_maintenance` (a row lock needs it) | a run's samples are readable only while its hypothesis claim is | yes | yes |

Migration 5057 also holds a protocol's id, which the foreign key on `supersedes`
did before 5056: it never changes, and an id that a version still names is not
given to another protocol, whoever writes it. This rule and the refusal to
delete a superseded protocol read what is committed now, so a protocol is
written, and deleted by itself, only in a READ COMMITTED transaction.

From 5057 on a protocol names only a workflow of its own group, a public one
too. The rule is asked when a protocol is written, gets another owner or is made
public. A protocol stored before keeps the workflow it names;
`docs/runbooks/5057-protocol-owners.sql` lists those of another group.

`episcience-migrate verify` refuses while a guard of 5056 or 5057 or a widening
guard (syntheses, samples, protocols) is disabled or a key does not cascade. `docs/runbooks/5056-check.sql` asks before the two
migrations for all they need, kernel migration 426 included, which gives a run
its own row security.

**Rust contract** (compile-time, versioned by the kernel pin, see
`docs/kernel-pin.md`): `ScopedPool::{connect_with_options, begin_as, read_as,
probe_session_gucs}`, `SessionGucMode`, `Viewer::{resolve, splice,
splice_write, detach_scoped, writable_groups}`, `TenancyDecl`,
`ClaimRepository::{default_decl_for_author, create_conn}`,
`AgentRepository::operator_of_author`, `EdgeRepository::create`,
`EventRepository::publish_or_log_conn`, `epigraph_engine::{recall::recall,
belief_query::get_belief}`, `epigraph_auth::{JwtConfig, EpiGraphClaims,
assert_production_secret}`.

**Never referenced** (outside the contract): kernel functions newer than head
110 other than C20's, any kernel trigger function, the kernel's literal table arrays,
`epigraph_node_tenancy`, `epigraph_link_operator` and its siblings,
`epigraph_seed`, `tenancy_exempt`, `epigraph.allow_declassify`.

What the migration lint enforces of this, in code (comments excluded; bodies
and string literals included): every kernel `epigraph_*` name must be one of
the contract's names (`epigraph_app`, `epigraph_maintenance`, the five C2
functions, the two C12 functions), or C20's function in a migration that
asserts version 2 or 3 as a statement of its own, which refuses the 114+ functions, the
kernel's prefixed tenancy trigger functions and the operator-link siblings;
no kernel `epigraph.*` setting may be named; and an explicit list refuses
`tenancy_exempt` and the kernel's unprefixed trigger functions at the pinned
head. The literal table arrays are not machine-checked (they are values, not
names); review covers them. The 5032 baseline predates the contract and keeps
the legacy `updated_at` triggers of `samples` and `protocols` on the kernel's
`update_updated_at_column()`; no later migration may reference it.

### Also created by 5033

- `public.episcience_session_is_privileged()` (SECURITY INVOKER, default
  EXECUTE): true when the current role is a superuser or has BYPASSRLS, when
  the session holds the kernel maintenance bypass (`epigraph_bypass()`,
  session_user), or when it runs inside a maintenance-owned definer
  (`epigraph_definer_bypass()`, current_user). EpiScience's row guards exempt
  only such sessions. It is plpgsql with early returns because Postgres checks
  EXECUTE on every function of an expression before evaluating it; a caller
  that reaches the last arm without EXECUTE on it gets an error, never true.
- NOLOGIN roles `episcience_rw`, `episcience_queue`, `episcience_maint_ops`
  (the grantees of EpiScience's table privileges and definers, which later
  migrations issue). Roles are cluster-scoped: each is created only when
  absent, and a pre-existing role of the same name is refused if any of the
  following holds (otherwise it is adopted; the list is what is checked, not
  a proof that the role equals a fresh one). It can log in or carries an
  elevated attribute; it is a member of any role (a fresh grantee is a member
  of nothing, which covers superuser roles, the predefined
  `pg_write_all_data`-class roles and every kernel role); it has a member
  other than the three EpiScience logins (apart from the admin-only grant
  PostgreSQL 16 gives a non-superuser creator); one of those logins is a
  member while being a superuser, BYPASSRLS or a kernel maintenance member;
  it already holds a privilege, an owned object, a policy or a per-role
  setting in this database or in the cluster's shared catalogs; or one of
  those logins has a member of its own. Each refusal is tested by running the
  block with throwaway role names (the kernel maintenance role included).
  Login roles are never created by a migration.

## Changing the contract

Adding, removing or changing an item is a new contract version:

1. a new migration that creates the check for `vN` (the assertion function
   gains the version) and asserts it first;
2. `CONTRACT_VERSION` bumped in `episcience_db::tenancy_contract`, with the
   probe's checks updated;
3. a new table in this file, and a negative test per new item;
4. a pin whose kernel provides every item (the canary shows this in advance).

Every EpiScience migration file from 5033 on is linted (`migration_lint`): it
opens with the contract assertion; never changes the session `search_path` and
pins exactly `search_path = public, pg_temp` on every function; qualifies every
object with `public.`; touches no kernel table, in top-level statements, DO
blocks, function bodies (where the maintenance definers' audit INSERT into
`security_events` is the one admitted kernel write) and dynamic SQL, with
comma-separated object lists read in full (one allowlisted detach excepted);
creates, alters or grants no role and switches no role (5033's own NOLOGIN
roles excepted), and issues no schema-, database- or cluster-level statement;
runs dynamic SQL only from a literal or a `%I`/`%L`-only `format()` literal;
never writes the kernel ledger; names only contract-v1 kernel objects; and
carries no uuid literal other than the two sentinels.

## Ownership model (migrations 5034, 5035)

Every EpiScience tenancy row carries the kernel's pair `(owner_group_id,
visibility)`: members of the owner group read it (`admin` / `writer` edit
it); a `public` row is readable by everyone. Authorship columns are recorded
and bound to the calling principal, never consulted for access.

| Class | Tables | Pair |
|---|---|---|
| ROOT | `syntheses`, `samples`, `protocols`, `blobs` without a sample | declared by the write (requested group if writable, else the caller's default group); a child of a non-public synthesis / group sample stays in the parent's group (as `group`); a public child of a team's public sample that names no group belongs to that team when the caller may write in it; every new version of a protocol stays in its predecessor's group (as `group` when the predecessor is `group`; another group is 403). For a `group` predecessor the database keeps this too (5052): the insert guard reads the predecessor `FOR SHARE`, stores the version as `group` and refuses another group, and the maintenance sweep carries a later narrowing to the versions after it. For a `public` predecessor the owner is a rule of the application only |
| DERIVED | the six synthesis children, `sample_claims`, `blobs` on a sample, `blob_claims` | always the parent's; follows the parent (propagation). The insert guard reads the parent `FOR SHARE` (5045, 5050), so an insert and a change of the parent wait for each other. A refinement or a child sample may hang under a public row of another group, which row security keeps from such a read; the guard then takes the lock through `episcience_lock_readable` (5051). A refinement is a ROOT: its insert waits for the parent synthesis the same way, but a later narrowing of the parent is not carried to it; the next maintenance sweep (or its next status change) narrows it |
| CLAIM-ATTACH | membership, `sample_claims`, `blob_claims`, `countersignatures` | the claim must be visible and public or owned by the row's group; a public sample or blob takes public claims only. The guard locks the claim (`episcience_lock_readable`, 5051), so an attach and a change of the claim's pair wait for each other: an attach that comes second is judged by the new pair, one that came first is hidden with its claim and the sweep narrows the row that cites it. A transaction that attaches several claims locks them in claim id order (`SynthesisMembershipRepository::replace_for_synthesis`, `figures.rs::link_all`). That `attach_figure` and its upload take a public claim only from a caller who may write the claim's owner group is a rule of the application (`figures.rs::refuse_another_teams_public_claim`), not of the database |
| FROZEN | `synthesis_shares`, `episcience_worker_state` | no pair; the share routes answer 410 |

Row guards (5035) are SECURITY INVOKER and fire in name order: require /
inherit, parent-pinned (a row's parent, prerequisites, superseded protocol
and attached claim are fixed at insert), author, claim guard / job
principal, owner-immutable / derived-pin, widening guard (syntheses,
samples, from 5058 protocols and from 5059 blobs: interlock
`episcience.allow_widen` plus every input public; from 5059 it locks the parent,
prerequisites, predecessor or sample it judges by, and never waits for one: `55P03`
while it is being changed), publish rule, and one
maintenance-owned DEFINER: the statement-level propagation of a parent's pair
to its children (a child sample follows only while it carries the parent's
old pair; another group's child is never re-owned, and a change that would
leave it under a group parent is refused).

A synthesis is public only while every input is: one asked public whose
parent or a prerequisite is not public is stored `group` at birth; a
non-public member claim narrows it as it attaches (marked `input_narrowed`);
any status change re-checks it (an input narrowed since). The application
applies the same REFUSALS with the same words (a widening re-checks
publishability; an observation links only a claim the attach rule admits; a
synthesis' membership set citing a non-public claim of a group other than
the synthesis' is refused as a whole), and the same narrowing AT BIRTH (a
refinement of a non-public parent, or a synthesis with a non-public
prerequisite, is `group`). So every refusal, and every birth visibility, is
identical before the guards exist (the deploy window between the expand and
contract steps) and after. Narrowing LATER, as a non-public member of the
synthesis' own group attaches or at a status change, is the guards' alone:
in the window it waits for 5035's data step (residual "Deploy-window
completions"). 5035's own data step narrows, and derives, what was written
without the guards, and refuses (with a HINT) rows only the operator can
decide.

Legacy rows are re-owned by an audited one-shot (`episcience-maint
backfill-owners`, maintenance-owned definers of 5034) between the expand and
contract migrations. Its reverse accepts only a manifest whose hash an APPLIED
run recorded in its own audit rows, mapping visibility the way the backfill
does. `docs/runbooks/5035-undo.sql` is the compensating script for the
contract step; `docs/runbooks/e1c-rollback-vocabulary.sql` then converts the
vocabulary back for the previous binary.

Countersignatures: `countersigned_by` is the recording principal; `signer_id`
is proven by an Ed25519 signature that STRICTLY verifies (no small-order key
or `R`) against the signer's registered signing key (`agents.key_kind =
'ed25519'`; a `derived` placeholder key has no holder). A `group` claim's
countersignature stays in the claim's group. A public claim's is `public`, and
belongs to the claim's team when the recording principal may write in that
team; otherwise to that principal's default group. Both columns are recorded
whoever owns the row.

## Row security and the definer set (migrations 5036, 5037)

5036 enables AND forces row level security on the 14 tables of the baseline,
5045 on the fifteenth, `blob_claims`, and 5056 on the sixteenth,
`run_samples`. Every policy
opens with the kernel's two bypass arms (`epigraph_bypass()`,
`epigraph_definer_bypass()`), so the migration owner and the
maintenance-owned definers pass, and calls no function outside the
contract-v1 helpers.

| Kind | Tables | Policies |
|---|---|---|
| T-PUB | the twelve ownership tables (`syntheses`, `samples`, `protocols`, `blobs`, the synthesis children except the job, `sample_claims`, `blob_claims`, `run_samples`) | `<t>_tenancy` FOR ALL: read = public OR owned by a session group (the kernel viewer's order, so `/* {VISIBILITY:x} */` splices read the same rows); write = owned by a WRITABLE group. RESTRICTIVE `<t>_update_owner` and `<t>_delete_owner`: changing or removing a row needs write access to its current owner (a public row is readable by all, editable by its owners only) |
| T-PRIV | `synthesis_jobs` | read = owned by a session group (no public arm); insert = writable group AND the job acts as the session principal; UPDATE / DELETE: bypass arms only (the queue definers) |
| T-APPEND | `countersignatures` | read and insert as T-PUB; UPDATE / DELETE: bypass arms only |
| T-CTRL | `synthesis_shares`, `episcience_worker_state` | one FOR ALL policy, bypass arms only |
| R | `synthesis_claim_membership`, `sample_claims`, `blob_claims`, `countersignatures`, `synthesis_provo_edges` (claim targets) | RESTRICTIVE `<t>_claim_visible`: the cited claim must be readable under the SESSION's own row security on `claims`, so a claim narrowed out of a reader's reach hides every row citing it at once |
| R | `protocols`, `run_samples` | RESTRICTIVE `protocols_workflow_visible` (the workflow, where one is named) and `run_samples_run_visible` (the run and its hypothesis claim): the same rule for the two links of contract v3 |

Every write names a principal: a statement-level guard (`tenancy_05_principal`,
SECURITY INVOKER) refuses (42501) any INSERT, UPDATE or DELETE on the 14
tenancy tables by a non-privileged session that carries no principal, before
any row is considered. Row security alone would let a session holding groups
but no principal write by group, and would turn an unstamped UPDATE or DELETE
into a silent 0-row success. Privileged sessions (the migration owner, the
maintenance-owned definers, foreign-key actions) pass.

Because a claim narrowed out of the owner's reach hides the membership row
that cites it, "every member claim is public" cannot be judged on the
session's own rows. The publishability helpers (used by the widening guard,
the publish rule and stage 6) take their member half from the definer
`episcience_members_all_public`, which counts over all citing rows and all
claims, and answers only for a row the caller may read (for any other id it
answers as for a row with no members, so it says nothing about rows the
caller cannot read). The parent and prerequisite halves stay on the
session's rows.

Grant matrix (every other grantee holds nothing on the 16; the kernel's
default privileges are revoked first):

| Tables | kernel app role | `episcience_rw` | kernel maintenance |
|---|---|---|---|
| the kept-SELECT set (the EpiScience tables the kernel's entity registry names; today `syntheses`) | SELECT | as below | as below |
| the twelve ownership tables | none (except kept-SELECT) | S, I, U, D | S, I, U, D |
| `synthesis_jobs`, `countersignatures` | none | S, I | S, I, U, D |
| the two frozen tables | none | none | S, I, U, D |

`episcience_queue` and `episcience_maint_ops` hold no table privilege: their
whole authority is EXECUTE on the maintenance-owned definers. The closed
definer set (owner `epigraph_maintenance`, `search_path` pinned, `lock_timeout`
set only where the table says so, EXECUTE
revoked from PUBLIC and granted to exactly one role):

| Definer | Migration | EXECUTE | Does |
|---|---|---|---|
| `episcience_maint_backfill_owners`, `episcience_maint_backfill_reverse` | 5034 | `episcience_maint_ops` | the one-shot legacy re-own and its manifest-bound reverse |
| `episcience_propagate_parent_tenancy` | 5035 | (trigger) | children follow their parent's pair |
| `episcience_propagate_blob_tenancy` | 5045 | (trigger) | a blob's claim links follow the blob's pair; refuses to make a blob public while it is linked to a claim that is not |
| `episcience_propagate_run_sample_tenancy` | 5056 | (trigger) | a sample's run links follow the sample's pair; refuses to make a sample public while it is linked to a run whose hypothesis is not |
| `episcience_protocol_id_unused` | 5057 | (trigger) | refuses a new protocol whose id an existing version names as its predecessor, counted over versions the caller cannot see |
| `episcience_protocol_predecessor_kept` | 5057 (5056) | (trigger) | refuses the delete of a superseded protocol whose workflow stays, counted over versions the caller cannot see |
| `episcience_queue_claim`, `_renew`, `_finish`, `_retry` | 5047 (5037; the claim 5058) | `episcience_queue` | take the next due job (`SKIP LOCKED`), principals in turn, or a running one whose lease is out, never one whose prerequisites have an open job, and hand out a claim token; a longer lease; `running -> complete / failed` (a failed job marks its unfinished synthesis failed); `running -> queued` later, within the attempt limit. Every call after the claim needs its token; never a second job row. The claim and the finish set their own `lock_timeout` (1 s) |
| `episcience_queue_hold` | 5047 | `episcience_queue` | locks a job that is running under the given token, for a run about to record its own failure; refuses any other (`QC001`) |
| `episcience_queue_take_failure` | 5047 | `episcience_queue` | hands out one synthesis that the claim or the finish marked failed (its id, the job's principal and workflow run, the reason), once, for its `synthesis.failed` event; an event that meets a schema being changed leaves its mark set for a later pass |
| `episcience_queue_defer` | 5047 (5046) | `episcience_queue` | `running -> queued` later with the claimed attempt returned, for a job that found the model unavailable; the worker's 24-hour age cap still ends it |
| `episcience_members_all_public` | 5037 | `episcience_rw` | whether every claim a synthesis or sample cites is public, counted over rows the caller cannot see; answers only for a row the caller may read |
| `episcience_lock_readable` | 5051, 5056 | `episcience_rw` | locks one synthesis, sample, claim or workflow `FOR SHARE` until the transaction ends, for the insert guards and for `figures.rs::link_all`; only a row the caller may read, and it says nothing about any other id |
| `episcience_lock_widening_inputs` | 5059 | `episcience_rw` | locks syntheses, samples or protocols `FOR SHARE NOWAIT` until the transaction ends, for the widening guard: it holds its own row by then, so waiting could close a circle with the sweep or with a sample's propagation. Only rows the caller may read; it says nothing about any other id. A member claim is not locked: one narrowed later is followed by the next maintenance sweep |
| `episcience_owner_worklist` | 5037, 5054 | `episcience_queue` | (synthesis, job principal) pairs needing stage-6 edges or a staleness recheck, only where that principal can still write the owner group; from 5054 by the kernel's live memberships (C20), the rule the worker's own session is resolved by, so a member through a role counts while the role does; ids only |
| `episcience_countersign_chain_head` | 5037 | `episcience_rw` | the stored link hash of the claim's latest countersignature whoever wrote it, never its signature, under the per-claim transaction lock; refuses a claim the caller cannot read, and an older head without a stored hash that the caller cannot read |
| `episcience_maint_sweep_narrowed` | 5037, 5050, 5052 | `episcience_maint_ops` | narrow-only: a public synthesis or sample that stopped being publishable becomes `group` (to a fixpoint); a synthesis is marked `input_narrowed` and gets one staleness event (naming only the non-public claims its own group owns); one audit row each. Each row is narrowed on its own: a row whose narrowing is refused stays as it is, gets a failed `episcience.maint.sweep_blocked` audit row (with the refusal's SQLSTATE) on every run, and does not stop the rest. From 5050 it also gives a derived row that is public under a group parent its parent's pair, with one audit row per child table and parent; a group row under a public parent is left as it is (`verify` names it). From 5052 a public version of a `group` protocol becomes `group` as well, along the chain of versions |
| `episcience_maint_unpublishable_public` | 5039, 5052 | `episcience_maint_ops` | every public synthesis or sample that is not publishable, and every public version of a `group` protocol (ids only), by the sweep's own rules: right after a sweep, exactly the rows it could not narrow. `episcience-maint tick` exits 3 while any remains, so the maintenance unit fails and alerts on every run until an operator acts |

Each countersignature stores the hash of its own signature (the link the next
one chains on). Uniqueness is per recording principal: `(claim, signer,
meaning, recording principal)`. From 5038 the row guard `tenancy_25_signature_hash`
(SECURITY INVOKER) refuses a countersignature without its link hash from any
non-privileged session (23502); a privileged session (the migration owner's
backfill, the privileged runtime) is exempt as the repair path.

## The worker (the worker split; migrations 5038, 5039)

`episcience-worker` runs the synthesis queue on its own application login
(`episcience_worker`: `epigraph_app`, `episcience_rw`, `episcience_queue`). It
acts as each job's `synthesis_jobs.principal_id`, never the payload: it
refuses a principal that cannot be resolved, has an operator link (kernel
parity), or may write no group; each stage's writes run in their own
transaction stamped as that principal, after re-resolving it and checking the
synthesis' owner group is still writable; an authority refusal ends the job
`failed: authority` and is never retried. The queue moves only through the
5037 and 5047 definers, the write that records a run's failure holds the job's
claim (`episcience_queue_hold`), and no job row is created for an existing synthesis: the
stage-6 retries and the staleness rechecks come from the owner worklist, each
item stamped as its own principal. Kernel PROV edges (the five planned
predicate / target shapes only) and their events are written in process on
the stage transaction, for public, publishable syntheses only; no binary holds
a kernel service credential. The kernel engine's reads take a plain pool
until it offers connection-scoped entry points, so the worker's engine reads
run unstamped (public rows only). The novelty backends are EpiScience SQL, not
the engine: they read on a stage transaction stamped as the job principal,
within the candidate's audience. The worker is the only runner: the
server's legacy in-process runner and its startup reconcile were deleted in
the cleanup batch, together with the retired service client; its switch
(`EPISCIENCE_INPROCESS_WORKER`) is only judged: asking for the runner refuses
the REST server's boot.

Every row guard stays SECURITY INVOKER. `episcience-migrate verify` (the
deploy guard) refuses a database whose definer set, row-security flags, table
ACLs, ledger-schema ACL, policy set (name, command, permissive or
RESTRICTIVE, bypass arms first, no world arm, contract helpers only, and the
exact USING and WITH CHECK of every policy's class) principal guards or the signature-hash guard differ
from the above, that holds a row owned by the world or seed sentinel, or
whose countersignature links are not whole (a row without its link hash, a
stored hash that is not the hash of its signature, a link to a hash no
countersignature of the same claim carries), or that holds a derived row
whose pair is not its parent's or a public version of a `group` protocol,
listing every finding.
`episcience-migrate backfill-signature-hashes` fills the link hashes an older
writer left out (rows written before 5037, by the previous binary while it
still runs, or in an `e1e-undo` window); it runs as the migration owner
because the hash is computed outside SQL.
5036 to 5054 set a transaction-local lock timeout: on a busy table they give
up (nothing applied) instead of queueing the service behind them; re-run. Ratchets R1-R5
(`crates/episcience-db/tests/{tenancy_coverage,owner_scoped_writes,policy_arms,privilege_matrix,definers}.rs`)
pin the same model from the tests' side; a future EpiScience table must be
added to the model (and its migration must repeat the REVOKE) or R1 and R4
fail.

The running processes are still privileged until they move to their own
logins, so row security changes nothing for them yet; the kernel application
role loses write access to the 14 baseline tables (the undo leaves
`blob_claims` under row security). `docs/runbooks/episcience-rls-undo.sql`
(row security off, pre-5036 grants back; refuses while an EpiScience login is
connected) and `episcience-rls-redo.sql` are the tested compensating pair.
Further back, `docs/runbooks/e1e-undo.sql` removes 5037 and 5036 entirely
(definers, the helpers' 5035 bodies back, principal guards, policies, row
security, grants, ledger rows; it keeps the countersignature link hashes and
the per-recorder key) so that `episcience-migrate run` re-applies both; only
then does `5035-undo.sql` run (and `e1e-undo.sql` itself refuses while
5038/5039 are recorded: `docs/runbooks/e1f-undo.sql` comes off first), and it refuses up front, changing nothing,
when the data holds a row a re-apply of 5035 would itself refuse (a
citation of a claim narrowed to another group after it was cited): such a
rollback would be one-way, so the answer is to roll forward.

## The request path (the application-login switch)

The REST server and the MCP server run on the `episcience_app` application
login (`epigraph_app`, `episcience_rw`), and every statement a request issues
runs on a session STAMPED as its caller
(`episcience_db::tenancy::EpiscienceDb`), so row security, the author binding
and the claim guards apply to a request exactly as they do to that caller's
kernel requests. There is no raw pool on the request path (ratchet R6), and
every write route and MCP write tool goes through the stamped transaction
(ratchet R7).

- **One authority decision per request** (kernel parity): the token's
  `agent_id` is the principal (none: 401 `principal_required`); a principal
  with ANY operator-link record, acting or retired, is refused 403 (operated
  agents are stdio-only in the kernel); one whose memberships or operator
  link cannot be read is refused 403. REST decides in the bearer middleware,
  after the scope check; MCP in `tools/call` only, so discovery
  (`initialize`, `tools/list`) keeps working with a principal-less token.
- **Reads** run on `read_as` (a stamped connection, or a stamped transaction
  behind a transaction-mode pooler). **Writes** run on `write_as`: one
  stamped transaction per request, refused BEFORE it begins when the caller
  may write no group. A handler that reads to decide a write (readability,
  the parent, the prerequisites, the owner group) does so on the same
  transaction; an unreadable row is 404, a readable one the caller may not
  write is 403.
- Body identity fields (`prepared_by`, `authored_by`, `uploader_id`, the
  observation's `agent_id`) are optional: absent means the caller; present
  and different is 403. A countersignature's `signer_id` is not an identity
  field: it names the key that signed, which may differ from the recorder.
- **A public observation belongs to the sample's team** when the caller may
  write in that team: its claim and evidence are `public` and owned by the
  team. Only a group of kind `team` counts. On a public sample of any other
  group (personal or `community`) the caller's default group owns the claim.
  The kernel picks the owner of the public evidence-to-claim edge: the
  caller's personal group, or the world group when the caller has no live
  personal group.
- **When a public claim with the same text already exists**, it is reused as it
  is, with the owner it has. Who owns the new evidence:
  - On a public sample of a team the caller may write in, the evidence is that
    team's, whoever owns the claim. EpiScience names the team and the kernel
    checks the name (`EvidenceRepository::create_for_owner`, kernel migration
    554).
  - The kernel keeps evidence on a team's claim with that team. When the claim
    is another team's and the caller may write in that team too, EpiScience
    names nobody, and the evidence is the claim's team's.
  - On any other public sample EpiScience names the caller's default group, as
    it does for a new claim, and the evidence is that group's: the
    owner is the one the writer declares, not whoever first wrote the words.
    The claim of another team the caller may write in is the exception above.
  - An observation the caller recorded before is answered with the evidence row
    it already has, and that row keeps its owner. The kernel knows a repeat under
    another owner by the writer recorded on the evidence's edge to the claim: if
    that edge was removed, or restored without its writer, the repeat can be
    stored as a second row.
- **An observation's evidence is as private as its sample.** Evidence takes
  its claim's visibility, and an observation's evidence names the sample and
  the observer, so an observation of a `group` sample reuses only a claim of
  that same group. A public claim with the same text is not reused: the group
  gets its own claim. This holds until the claim is published: the kernel's
  `epigraph_publicize_claims` makes the claim's evidence public with it, so
  publishing an observation's claim also publishes who observed it and the id
  of the sample. The sample itself stays `group`.
- **Boot refusals** (both binaries): `DATABASE_URL` is read from the unit
  environment only (no `.env` file); a privileged DSN variable in the
  environment (`MAINTENANCE_DATABASE_URL`,
  `EPISCIENCE_MIGRATION_DATABASE_URL`), or another EpiScience login's DSN
  variable (`EPISCIENCE_MAINT_DATABASE_URL`,
  `EPISCIENCE_WORKER_DATABASE_URL`), refuses; a session that is a superuser,
  BYPASSRLS, reaches the kernel maintenance or seed role by membership, or
  runs under a role switch refuses; then the contract, schema and
  session-GUC probes. `episcience-worker` is the only synthesis runner (the
  server's legacy in-process runner is deleted; a leftover
  `EPISCIENCE_INPROCESS_WORKER` that says off is ignored with a warning, one
  that asks for the runner refuses the REST server's boot).
- **Retired service variables** (every binary: server, MCP, worker,
  maintenance, migrator): the retired service client's and service
  identity's variables (`EPIGRAPH_CLIENT_ID`, `EPIGRAPH_CLIENT_SECRET`,
  `EPIGRAPH_SERVICE_TOKEN`, `EPIGRAPH_SERVICE_AGENT_ID`) refuse boot, first,
  even when empty: nothing reads them, and a principal-less kernel credential
  must not ride along in a unit's environment.

## The detach (migration 5040, the cleanup batch)

Contract v1 lets EpiScience reference kernel objects, never attach code to
them. The one EpiScience object that sat on a kernel table, the legacy
`edges_shared_evidence` AFTER INSERT trigger on `public.edges` with its
function `create_shared_evidence_factor()` (from the hand-applied
`001_initial_schema.sql`; the 5032 baseline never created it), is dropped by
5040 (`DROP ... IF EXISTS`: a no-op on a baseline-built database). It is the
migration lint's only kernel-object allowlist entry, admitted at that version
only. With it the kernel no longer derives `shared_evidence` factors from
`analysis --provides_evidence--> claim` edges (residuals register); its
undo, on an explicit decision only, is `docs/runbooks/5040-undo.sql`. The undo
only un-records 5040 and leaves the trigger off: kernel migration 217 took the
application role's INSERT on `factors`, so a restored trigger would fail the
second evidence edge from one analysis.

## Residuals register

Accepted residuals of the tenancy series, class-level. Each names what closes
it.

| Residual | Effect | Closed by |
|---|---|---|
| Revocation lag (B-S1) | narrowed: an ACCESS token revoked at the kernel (`POST /oauth/revoke` with that token, which puts its `jti` on kernel migration 141's denylist) is refused by both EpiScience listeners from its next request (401; 503 while the denylist cannot be read; the boot probe's C15 refuses to start on a kernel without the denylist or without the application role's SELECT on it). Revoking only the refresh token, or retiring the client, revokes no access token already issued: those keep working at EpiScience until their expiry (at most one hour). On the MCP listener, `tools/call` accepts only `aud = episcience` tokens by default (`mcp/http.rs` `EXTENSION_AUDIENCE`; 2f3b6a0, #78): the kernel gateway obtains one per call through the kernel's RFC 8693 token-exchange grant, which refuses a subject token whose `jti` is on the denylist or whose client is no longer active and mints the token for at most 5 minutes (its own `jti`): an access-token revocation or a client that is retired or suspended therefore reaches `tools/call` at the next exchange, and an exchanged token already issued within 5 minutes (a figure token issued under one ends no later than it does). Revoking only the refresh token leaves the subject access token exchangeable, so on `tools/call` too it keeps working until its expiry (at most one hour). Kernel-audience tokens still initialize and list tools there, and reach `tools/call` while the deploy-transition switch `EPISCIENCE_MCP_ACCEPT_KERNEL_AUDIENCE_ON_CALL` is set. The REST listener accepts only the kernel audience (`middleware.rs` `EXPECTED_AUDIENCE` = `epigraph-api`) and keeps the up-to-one-hour window of a kernel token: ACCEPTED, as on the kernel itself (backlog 3f5f5b16) | REST requiring an audience-scoped EpiScience token (not planned) |
| Application-asserted session settings (B-S3) | the database-side principal checks catch EpiScience bugs; a compromised application or worker login could stamp any group on kernel tables. Only the maintenance login is narrow | not closable by EpiScience alone (kernel design) |
| Shared token secret | EpiScience verifies kernel tokens by the kernel's JWK Set (`EPIGRAPH_JWT_JWKS`, its Ed25519 public keys: verify-only, it can mint nothing) and also accepts any HS256 token signed with the shared secret (`EPIGRAPH_JWT_SECRET`) while the accept window is open (87c47c3, #89; backlog 1a8bde83). The window is kept for tokens minted before the kernel signed EdDSA, but nothing checks when a token was minted: a holder of the secret can mint tokens, with either audience, that both listeners accept until the secret is removed. Until the JWK Set is configured the shared secret alone is the verifier. The tenancy series confines the secret to the server and MCP units' environment | retiring the HS256 accept window: an operator removes `EPIGRAPH_JWT_SECRET` from both units once the JWK Set is configured and the tokens minted under the secret have expired (then rotates it on the kernel; `docs/deploy.md`) |
| Narrowing lag (RS4 class) | a public synthesis or sample whose input is narrowed out of band, or a public version of a protocol narrowed after it, stays public until the narrowing sweep runs (the maintenance timer, every 2 minutes, from the worker split); text already copied into a narrative is not retracted | by design (privatization is not retroactive) |
| Chain head across writers | `episcience_countersign_chain_head` returns the stored link hash of a claim's latest countersignature to any caller who may read the claim, including one the caller cannot read itself (the chain must span writers): the caller learns that an attestation exists, not who made it (a raw signature over the known message would identify the signer and meaning by trial verification, so it is never returned for such a row) | by design |
| Writer-asserted link hashes | the stored link hash is written by the recording session and not recomputed by the database: 5038 refuses a MISSING hash from a non-privileged session but cannot refuse a WRONG one (the link hash is BLAKE3, which the database cluster does not provide; `pgcrypto` is the only hashing extension available). A wrong value breaks the chain for the next writer until `episcience-migrate verify`, which recomputes every hash and checks every link as the migration owner, names it (detection at each verify, not prevention; B-S3 class: a buggy or compromised application login). The maintenance tick cannot run that check periodically: its login holds no table privilege by design | a database-computed link (e.g. a `pgcrypto` digest the trigger fills itself, so the writer never supplies it): a change of the chain format, left to a follow-up |
| Link hashes missing until the backfill | a countersignature written without its link hash (before 5037, by the previous binary during the deploy, or in an `e1e-undo` window) that heads its claim and is hidden from a later writer makes the chain head refuse that writer until the next link exists; `verify` refuses such a database | `episcience-migrate backfill-signature-hashes` at deploy (after the migration and again after the binary install) and after any undo/redo cycle; from 5038, a non-privileged session cannot write such a row at all |
| Samples the sweep cannot narrow | a public sample with a public child sample owned by another group (legal under a public parent) cannot become `group`: the child would sit under a group sample in another pair, which the propagation refuses. The sweep leaves that sample public, records a failed `sweep_blocked` audit row for it on every run, and narrows everything else; the maintenance tick alerts (exit 3) on every run while it lasts | an operator detaches or re-owns the child (a privileged session; the parent column is fixed for everyone else); an automatic rule for such children is an open design decision |
| Member publishability oracle | `episcience_members_all_public` is callable by every application session: for a row the caller can read (a public row, or one of its own groups), it answers whether some cited claim is now hidden or not public, before the sweep narrows that row. No id is revealed, and nothing about a row the caller cannot read | by design (the guards need the answer); answering only inside trigger context would change the grant model |
| Re-recorded attestations | the signed message does not name the recording principal, so a principal who can read an attestation can record the same signer's signature once more under its own name; verification then lists both, each with its recorder. Nothing aggregates countersignatures | by design (the recorder is the principal, the attester is the key); refuse a visible duplicate if an aggregate ever counts them |
| Worklist items that never advance | the owner worklist skips syntheses whose job principal lost write access to the owner group, but not those whose principal was later linked to an operator (the worker refuses those), nor items whose recheck keeps failing, nor a `stage6_pending` synthesis whose only unwritten outbox row names a claim its principal can no longer read (the definer reads the outbox with the bypass; the principal's session cannot see the row, writes nothing, and the worker counts that as a skip, not progress). The worker holds a skipped item back for a growing number of periods (1, 2, 4 ... 64; in-process state, reset at restart) and asks the definer for that many more, so a held item takes no slot; it logs an ERROR every 5 consecutive skips of one item. More held items than the definer's bound (1000) minus the per-period limit could still fill the list | the kernel exposing the operator check to maintenance, so the definer filters those items too; the hidden-row case ends when the claim is readable again (the row is then discarded, below) |
| Guards behind a missing privilege | on the append-only tables (`synthesis_jobs`, `countersignatures`) the owner-immutable and derived-pin triggers are unreachable by any non-privileged session (no UPDATE privilege, bypass-only UPDATE policies); they stay as defence in depth | none needed |
| Published PROV edges after narrowing | a synthesis narrowed after publication keeps the kernel PROV edges already written (they name only its id and public endpoints) | by design |
| Edges of a failed attempt | a retried job re-plans its stage-6 outbox from scratch: every unwritten row of the earlier attempt that the principal's session can see, pending or deferred, is discarded. A row naming a claim that has left the principal's reach survives the replan unseen (row security filters the DELETE), but it is never written: before writing or deferring anything, the in-process writer discards every unwritten row whose claim no cluster of the synthesis cites, the first time a session can see the row (rows accumulated before the replan rule are discarded the same way). A kernel PROV edge that the earlier attempt already WROTE for a claim the retry no longer cites stays (it names the synthesis and a public claim; the application role cannot delete kernel edges) | by design (kernel rows; admin-only removal) |
| Membership rows hidden from a retry | stage 2's membership replace runs on the same row-secured session, so a membership row naming a claim that has left the principal's reach survives a retry unseen. While hidden it makes the synthesis non-publishable (the publishability rule counts every membership row: fails safe, the synthesis completes `group`); if the claim becomes readable again, the row reappears in the synthesis' membership although the narrative no longer cites the claim. No kernel edge follows from it (the writer checks the clusters) | a maintenance-owned discard of a synthesis' hidden derived rows, if the stale member matters |
| Legacy PROV edges | kernel PROV edges written before the tenancy series are world-owned and unsigned | not re-owned (kernel rows) |
| Figures of a narrowed claim | a public blob linked to a public claim (`attach_figure`) stays public when the claim is later narrowed: the link disappears at once for everyone who cannot read the claim (the claim-visible policy), but a caller who already holds the blob's id can still read the file | by design (privatization is not retroactive); a file on public claims is public only when the caller asks for it (`visibility`, no default) |
| Figure token as a credential | whoever holds a figure token can upload, without an access token, the files it lists (by SHA-256 and size) onto the claims it lists, as the agent it was issued to. It has no revocation of its own: it lives at most 10 minutes and ends no later than the access token it was issued under. The agent's write access is decided again at the upload, and the file is refused (409) when the claims no longer give it the owner and visibility it was announced with | by design (an MCP session holds no token the REST API accepts); off unless `EPISCIENCE_FIGURE_UPLOAD_TOKEN_KEY` is set (its own key, not the blob upload key; its holder can sign for any agent) |
| Blob hash oracle | the content-addressed blob store reveals whether content with a given hash exists | open |
| External blob locations | an external blob's `location_uri` is part of its row, so every reader of the blob sees it (metadata, the `/download` answer): for a PUBLIC external blob, or one on a public sample, that is every token holder, and the URI can name an instrument host, a volume or a bucket | by design (the location is what the blob is); register a blob whose location names infrastructure with `visibility: group`, or on a sample that is `group` |
| Self-attested external verification | any writer of an external blob's owner group may post an observation (`POST /api/v1/eln/blobs/{id}/verification`), including the agent that registered it, with no access to the store; the server only compares the posted hash with the row's. `GET .../verify` therefore never answers `integrity_ok` for an external blob (always null: the server re-hashed nothing) and shows the attestation instead: `verify_status`, `last_verified_by`, `uploader_id` and `self_attested` | accepted (operator 2026-11-17, backlog b7a15c4f): `integrity_ok` is never set for external blobs; a consumer that needs an independent attestation checks `self_attested` and `last_verified_by` |
| Kernel foreign keys (RS6) | `countersignatures.claim_id` (RESTRICT) and `sample_claims` and `blob_claims` (CASCADE) reference kernel claims; the references to kernel agents and groups written before 5056 are RESTRICT. The rule of contract v3 holds for keys added from 5056 on | open |
| Public-only seeding | until the engine offers connection-scoped reads, the worker seeds and scores public claims only, so a principal's private claims do not join their new syntheses (fails safe). A wiki article's theme seed is public-only too, so `wiki_generate_article` counts only a theme's public members | kernel engine stamped reads, then the EpiScience follow-up (including widening the wiki gate in `KernelClaimRepository::theme_for_wiki_as`, whose doc gives the predicate) |
| Recall audit rows | the kernel's pool-based recall entry point writes an instance-wide audit row carrying the query text and the returned claim ids | the same follow-up (stage 1 on the connection-scoped recall) |
| Suspended-client jobs | jobs already queued by a since-suspended OAuth client run until the job age cap (24 hours) | the age cap |
| Agents with their own OAuth client | such agents act in their own groups, not their operator's | kernel parity (kernel question) |
| Seeds from another of the owner's groups | closed by the worker split's seed filter: a public synthesis takes public claims only, a group synthesis public claims plus claims of its own group | closed |
| Events of group syntheses | `synthesis.*` events are published for publishable (public) syntheses only; a group synthesis emits none | by design (the kernel events table has no row security) |
| Deferred PROV edges | a group synthesis' outbox rows are deferred (`private`); after it is widened, the worker's `stage6_pending` worklist writes its kernel edges within a minute | by design |
| Content-dedup existence oracle | closed by the request-path switch: the observation's claim is written on the caller's stamped session, which cannot see another group's non-public claim, so the kernel's dedup cannot return it; the caller gets its own claim and learns nothing about the other one | closed |
| Audit rows the reverse trusts | the backfill reverse trusts `episcience.maint.backfill_owners` audit rows; the narrow maintenance login cannot write them, but an application-role login can write `episcience.`-prefixed audit rows until the kernel restricts the prefix | the kernel's `episcience.` audit-prefix restriction |
| Signer key kind on the application role | closed: the boot probe asserts the application role's SELECT on `agents.key_kind` under C13 | closed |
| Deploy-window completions | between the expand step and the contract step, a public synthesis that takes a non-public member of its OWN group (a member of another group is refused, as after the contract step) is not narrowed until 5035's data step runs (minutes; its kernel edges and events are still withheld by stage 6's publishability check) | the contract step |
| Rollback to the pre-ownership binary | that binary reads samples, protocols and blobs with no ownership filter (and countersignatures by claim), so a row written as `group` in one of those tables becomes readable by every token holder after a rollback; `docs/runbooks/e1c-rollback-vocabulary.sql` prints the per-table count first, for the operator to decide on before starting that binary | operator decision at rollback time |
| Stranded running jobs (CLOSED) | a job cut off mid-stage (a kill, a crash, a stop timeout), or one whose `finish` / `retry` call does not go through (a transient failure is tried four times), stays `running` until its lease is out; its open stage transaction rolled back. (A transient database failure, or a schema being changed, in the authority checks or of a stage's session is retried like any transient failure, never taken as an authority refusal) | closed by 5047: the claim definer takes a running job past its lease again, or ends it once its attempts are used, and the worker then publishes the synthesis' failure |
| Unstamped novelty reads (CLOSED) | the worker used to score novelty on its unstamped application pool, where the candidate's job row is owner-private, so it found no prior and scored every synthesis as fully novel (fail safe, no leak) | closed in the request-stamping batch: stage 7 reads on the stamped stage transaction as the job principal (a reader other than the job principal is refused). Syntheses scored by the worker before the fix keep their stored score until rescored |
| Shared-evidence factors after the detach | 5040 removed the legacy EpiScience trigger that derived kernel `shared_evidence` factors from `analysis --provides_evidence--> claim` edges; nothing maintains those factors now (existing rows stay) | a kernel-owned derivation, if the factors are wanted (the legacy trigger cannot come back: it fails edge writes since kernel migration 217) |
| Contract test gap | C1 (a missing kernel role) is not exercised by a test: the kernel roles are cluster-scoped and shared with other workloads, and dropping or renaming one would break them. It is asserted by 5033 and the boot probe | review |

Dropped blob upload follow-ups: dropped (operator 2026-11-30, backlog 77f9bea2).
Two follow-ups of the streamed upload are not built. (1) Skipping an upload
whose declared hash is already stored: answering "already stored" would widen
the Blob hash oracle above, which this decision leaves open. (2) A resumable
upload session (it would need its own table). A large file takes the
out-of-band path instead: MCP `attach_blob` in upload mode issues a short-lived
upload token, and the bytes are streamed to `PUT /api/v1/eln/blobs/upload`
(off until `EPISCIENCE_UPLOAD_TOKEN_KEY` is set, and capped by
`EPISCIENCE_MAX_UPLOAD_BYTES` like every upload; `docs/deploy.md`). An
interrupted upload is sent again in full, with the same token while it lives
(a replay of the same token and bytes returns the same blob, so this is safe
even if the first attempt had in fact been stored), or with a fresh token once
it expires (a fresh token carries a new blob id, so if the first attempt had in
fact been stored, the resend records a second blob with the same content).
