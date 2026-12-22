# The Experiment Filer

The Experiment Filer files each agent-run experiment from the run's contract files alone, with no hand
filing (backlog a4002bc2). It is a service in this repository, beside `episcience-worker`, in its own crate
`crates/episcience-filer`.

It is built in phases. **Only phase 0 exists.** Phase 0 is shadow mode: it reads, validates and journals
the plan it would execute, and sends nothing anywhere.

| Phase | Backlog | State |
|---|---|---|
| 0, shadow mode | 28dde255 | this document |
| 1, kernel writer | f376c374 | not built |
| 2, EpiScience records | b35c944e | not built |
| 3 instrument sessions, 4 notebook view | under a4002bc2 | not built |

## What phase 0 does

- Reads the run contract: a manifest (`MANIFEST.sha256` or `MANIFEST.b3`), `RUN.json`, `RESULT.json`.
- Validates each complete run directory and rejects one that lacks a contract file or whose manifest does
  not verify, with a typed reason per failure.
- Builds the filing plan for an accepted run: one record per write a later phase would make, each under a
  deterministic key (campaign, cell, event, content hash).
- Appends the outcome and the plan to an outbox journal: append-only JSONL, fsynced, one JSON line per
  record.

What it does not do: it holds no credential, opens no socket and no database connection, and writes
nothing under the watched root. The crate depends on no `episcience-api`, `episcience-db` or kernel crate.
Its only output is the journal file.

## What it reuses

Phase 0 calls nothing. The plan names the existing surface the later phases call, so they add a client,
not a route:

| Record (`event`) | Existing surface | Where |
|---|---|---|
| `campaign_sample` | `POST /api/v1/eln/workflow_runs` (`workflow_id`, `canonical_name`, `started_at`, `labels`, optional `prepared_by`, `visibility`, `owner_group_id`) | `crates/episcience-api/src/routes/workflow_runs.rs` |
| `run_sample` | `POST /api/v1/eln/samples` with `parent_sample_id` | `crates/episcience-api/src/routes/samples.rs` (`create_sample`) |
| `host_observation` | `POST /api/v1/eln/samples/:id/observations` (`content`, `relationship`) | same file (`add_observation`); MCP `add_observation` in `src/mcp/observations.rs` |
| `blob/<path>` | `POST /api/v1/eln/blobs`, multipart (`file`, `sample_id`, `labels`, `properties`, optional `uploader_id`, `visibility`, `owner_group_id`) | `crates/episcience-api/src/routes/blobs.rs` (`upload_blob`); MCP `attach_blob` in `src/mcp/blobs.rs` |
| `gate/<name>` | the kernel's `POST /api/v1/claims` | kernel repository, `epigraph-api` |
| `data_pointer` | `POST /api/v1/eln/blobs/external`: the run's manifest file registered as an external blob; no bytes move. `location_uri` = `<data_root_uri>/<manifest_file>` (the manifest file, not the data directory: the server checks the bytes at `location_uri` against `content_hash`), `filename` = `manifest_file`, `hash_algorithm` and `content_hash` = the tag and the hex digest of the plan's `<algorithm>:<hex>` `manifest_hash`, `is_manifest: true`. Not in the plan yet: `size_bytes` (the route wants the manifest file's own size; `total_bytes` is the size of the data it lists) and `sample_id` (the run sample, which the action does not name). `location_uri` is required, so a run with no `data_root_uri` cannot be filed | `crates/episcience-api/src/routes/blobs.rs` (`register_external_blob`); MCP `register_external_blob` in `src/mcp/blobs.rs` |

Three facts about that surface the later phases must plan for:

- `POST /api/v1/eln/workflow_runs` is idempotent for the calling agent on (`canonical_name`, `workflow_id`,
  `started_at`), the route's `content_hash`: the first call answers 201 with a new sample, a replay 200
  with the same `sample_id` and no write (other `labels` on a replay change nothing). The same instant in
  another UTC offset is the same run; a different `started_at` is a new run. A matching row the caller
  cannot read, or one another agent prepared, is not returned. The other routes are not idempotent, so a
  writer still looks every other key up before it writes.
- That route requires `workflow_id` (a UUID) and `started_at`. Phase 0 treats both as optional in
  `RUN.json`, and no contract file gives a campaign's start time.
- EpiScience hashes uploaded blobs with BLAKE3 (`BlobRepository::store`); campaign manifests are usually
  SHA-256, which an external blob accepts (`hash_algorithm` `blake3` or `sha256`, migration 5043).

## The contract as implemented

**No schema for the contract files existed** in this repository or in the kernel repository when phase 0
was written. The schema below is the minimum the backlog items imply. Every field name is an assumption
until the owner confirms it against a real run directory; each is marked `INVENTED` in
`crates/episcience-filer/src/contract.rs`. Unknown fields are ignored.

`RUN.json`

| Field | Required | Meaning |
|---|---|---|
| `campaign` | yes | The campaign. First part of every key. |
| `cell` | yes | The run's cell within the campaign. Second part of the key. |
| `workflow_id` | no | The EpiGraph workflow UUID, for the `workflow_runs` route. |
| `canonical_name` | no | The workflow's canonical name. Absent: `campaign` is used. |
| `step_id` | no | The pre-registered workflow step the gate claims link to. |
| `started_at` | no | When the run started, verbatim. |
| `data_root_uri` | no | Where the run's data lives. Becomes the gate claims' `source_url`. |
| `host` | no | Host or instrument readiness, free-form. Becomes an observation. |
| `small_files` | no | Relative paths of the small files to upload as blobs. Each must be in the manifest. |

`RESULT.json`

| Field | Required | Meaning |
|---|---|---|
| `status` | yes | How the run ended, verbatim. A failed run is filed like a successful one. |
| `finished_at` | no | When the run ended, verbatim. |
| `gates[].name` | yes | The gate's name, unique within the run. |
| `gates[].verdict` | yes | The verdict, verbatim. |
| `gates[].statement` | yes | The claim text. Filed word for word. |
| `gates[].step_id` | no | Overrides `RUN.json`'s `step_id` for this gate. |

Manifest

- One line per file, as `sha256sum` and `b3sum` print it: 64 hex digits, two spaces (or a space and `*`),
  the path. `MANIFEST.sha256` carries SHA-256 digests, `MANIFEST.b3` BLAKE3 digests. The escaped form
  (`\` prefix) and BSD-style tagged lines are refused as malformed.
- It verifies when every line parses, no path is listed twice, and every listed file exists, is a regular
  file and has the listed digest.
- A path that is absolute, has a `..` component, or resolves through a symlink to somewhere outside the
  run directory is refused. So is a contract file that is such a symlink.
- A contract file (`RUN.json`, `RESULT.json`, either manifest) is read only when it is itself a regular
  file: a symlink, even one inside the run directory, a FIFO, a socket or a device is refused unread, by
  the validator and by the watcher's skip check alike. `RUN.json` and `RESULT.json` are capped at 16 MiB,
  a manifest at 64 MiB (about 600,000 listed files; confirmed by the contract owner: a manifest of exactly
  64 MiB is read, one byte more is refused). The cap is checked on the metadata and again on a capped
  read. The file type is checked before the open, so a file swapped for a FIFO in between still blocks
  the open; phase 0 accepts that race rather than take a `libc` dependency.
- A file present but not listed is reported, and rejects the run unless the validator is told to allow it
  (`ValidatorOptions::allow_unlisted`, off by default). The manifest files are exempt; `RUN.json` and
  `RESULT.json` are not, so the manifest must list them.
- When both manifests are present, both are verified and `MANIFEST.sha256` is the primary.
- Only attested bytes are filed. `RUN.json` and `RESULT.json` are parsed from one read; each manifest that
  lists them must list the digest of exactly those bytes, or the run is rejected with
  `contract_file_changed` (the file changed between the read and the verification).
- The run's content hash is the hash of the primary manifest file's own bytes, written
  `sha256:<hex>` or `blake3:<hex>`.

These manifest rules are also assumptions to confirm: that the manifest lists the two JSON files, that
the content hash is the hash of the manifest file, and the choice of primary.

## Completeness

The manifest is the completeness signal. It lists the digest of every other file, `RESULT.json` included,
so it is written last.

- A directory with a manifest is a complete run directory. It is validated and journaled.
- A directory with `RUN.json` and no manifest is still running. It is reported as pending and never
  journaled.
- Run directories sit exactly at `<campaign>/<cell>` below the root (decided by the contract owner). The
  root holds campaign directories, a campaign directory holds cell directories, and only a cell directory
  can be a run directory. The scan never descends into a run directory and does not follow symlinks.
- A manifest or `RUN.json` directly in a campaign directory, or in the root, is a stray contract file. It
  is a scan error naming its path (for example `campaign-a/RUN.json: stray RUN.json at campaign level;
  ...`), reported in the scan summary's `errors` on every scan until it is removed and never journaled.
  The campaign directory is not treated as a run, so every cell below it is still scanned and filed.
- A run directory nested one level too deep is not filed, but it is not hidden either. In a cell directory
  with no contract file, each manifest or `RUN.json` in a subdirectory (`<campaign>/<cell>/<dir>/RUN.json`)
  is a scan error naming its path, reported like a stray file and never journaled. This is also how a
  filer root set one level too high shows up: every run then sits one level too deep. Nothing two or more
  levels below a cell directory is looked at.
- A directory below the root that cannot be scanned (its name is not UTF-8, or listing it fails; a cell
  directory with no contract file is listed too) is journaled as a rejection, `unscannable_directory`,
  keyed by its path alone (no campaign, no cell), and its subtree is skipped. One bad directory neither
  stops the scan nor disappears from the journal. A non-UTF-8 name is written with `\` doubled and each
  invalid byte as `\xNN`. Only a root that cannot be listed, a directory that vanished mid-scan, a stray
  contract file and a run directory nested below a cell are reported as errors and not journaled.

A run that never writes a manifest stays pending for ever. That a host was lost is a fact from the
orchestrator's log, which phase 0 does not read (see "Not in phase 0").

A complete directory can still be caught half-copied, when a sync delivers the manifest first. It is
journaled as rejected, re-validated on every scan, and journaled as accepted by the scan that sees the
finished copy. An accepted run is skipped afterwards without re-hashing its data.

Decided by the contract owner (backlog eedbb6a2): the manifest cap is 64 MiB (see "The contract"), and
run directories sit exactly at `<campaign>/<cell>`, so a stray `RUN.json` or manifest at campaign level
is a scan error that names the file and no longer turns the campaign into a run that hides its cells.
Both answers are pinned by tests in `crates/episcience-filer/tests/shadow_scan.rs`.

## The journal

Two kinds of line:

```json
{"type":"record","key_id":"<blake3 hex>","key":{"campaign":"c","cell":"a","event":"gate/G1","content_hash":"sha256:..."},"action":{"kind":"submit_gate_claim", "...": "..."}}
{"type":"run","run_id":"<blake3 hex>","run_dir":"c/a","manifest_hash":"sha256:...","outcome":"accepted","campaign":"c","cell":"a","rejections":[],"warnings":[],"records":["<key_id>", "..."]}
```

- A run is one write (its new record lines, then its run line) followed by `fsync`. The run line is the
  commit marker.
- A record is written once per `key_id`. A run line is written once per `run_id`, which covers the
  directory, its manifest hash and the outcome. Scanning an unchanged root again appends nothing, also
  after a restart.
- A torn last line, left by a crash, is dropped when the journal is opened: the file is truncated back to
  the last whole line. Records whose run line was lost stay, and the next scan appends only what is
  missing. A malformed line anywhere else refuses the open.
- A line whose id does not match its content refuses the open too, wherever it is: a record whose
  `key_id` is not the id of its key, or a run line whose `run_id` is not the digest of its other fields.
  Such a line was edited, not torn. A record's `action` is outside its `key_id`, so an edit there is not
  detected.
- No line carries a timestamp or an absolute path. The same run directories give the same bytes.
- One writer per journal file. The journal takes no lock.

The campaign sample's key has no cell and no content hash, so it is journaled once per campaign, from the
first run seen (runs are visited in sorted path order).

## Running it

```bash
EPISCIENCE_FILER_ROOT=/path/to/campaigns \
EPISCIENCE_FILER_JOURNAL=/var/lib/episcience-filer/outbox.jsonl \
  cargo run -p episcience-filer --bin episcience-filer
```

| Variable | Meaning |
|---|---|
| `EPISCIENCE_FILER_ROOT` | Required. The directory holding the campaign directories (run directories sit at `<campaign>/<cell>` below it). Read only. |
| `EPISCIENCE_FILER_JOURNAL` | Required. The journal file. Keep it outside the root, on durable storage. |
| `EPISCIENCE_FILER_POLL_SECS` | Optional. Seconds between scans. Unset: one scan, then exit. |

Each scan prints one JSON summary to stdout. Like every EpiScience binary (`docs/deploy.md`), it refuses
to start when a retired service-client or service-identity variable is set. It is not part of the deploy
procedure yet: phase 0 has no unit and no place in the promote step.

Tests: `cargo test -p episcience-filer`. They need no database. `tests/golden_journal.rs` compares the
journal for a fixed set of run directories with `tests/fixtures/golden_journal.jsonl`, which
`tests/fixtures/golden_journal.py` computes from the format described here, without the crate (Python
`hashlib` and the `blake3` package); a format change regenerates it with that script.

## Not in phase 0

- **The orchestrator's logs.** The parent item has the watcher read orchestrator logs as well as run
  directories. Their format is defined nowhere, so phase 0 reads run directories only.
- **The workflow outcome at campaign close.** No contract file says a campaign has closed, so the plan has
  no outcome record.
- **The comparison with the hand-filed campaign.** 28dde255 is done when the plan generated from an
  already hand-filed campaign matches the hand-filed records. That needs the real run directories and has
  not been run.

## What the later phases add

Phase 1, the kernel writer (f376c374)

- A writer, the only part that holds a credential, files the journaled plan to the kernel over REST under
  the filer's own service agent. The identity is the kernel's allowlisted service-client path (the path
  c4cad28e asked for): a `service` OAuth client that mints with the `client_credentials` grant, whose
  agent the operator names on the author-binding allowlist for one registered human (kernel migration
  149; see the kernel's
  [`docs/tenancy.md`, "Arm (c): the author-binding allowlist"](https://github.com/epigraph-io/epigraph/blob/main/docs/tenancy.md#arm-c-the-author-binding-allowlist-migration-149)).
  What that path requires of the writer:
  - It calls the kernel's REST API with its own bearer token. It never runs an MCP HTTP listener under
    its agent's key: that listener writes every principal-less caller as its signer agent, and it
    refuses to start, and refuses every call, while that signer is an allowlisted agent.
  - Its agent holds a writer membership in exactly one target group, and every write names that group.
    That group must be one the bound human operator writes: an allowlisted writer writes only into
    groups its operator writes, so a claim in any other group is refused (`OPL02`) once the binding is
    armed. A write on the default declaration lands in the agent's own personal group, which its
    operator does not write, and is refused the same way. The single membership is also the
    containment for evidence, edge and belief writes, which the binding does not gate.
  - Minimal scopes (claim reads and writes, evidence and edge writes); no admin scope.
- Its credential source is `EPISCIENCE_FILER_CREDENTIALS_FILE`, the path of a file holding that client's
  id and secret, read by the filer process only (`docs/deploy.md`, "`episcience-filer` (names only)").
  It is a new path, not the old service client revived: the retired service variables stay refused by
  every binary, the filer included.
- Gate claims are filled only from `RESULT.json`: methodology `direct_observation`, evidence `empirical`,
  Document evidence with `source_url` = the data root URI and `checksum` = the manifest hash, moving to
  Dataset evidence once c8beb101 lands. Each is linked to the pre-registered workflow step.
- Every write carries its deterministic key and is looked up before it is written.
- A verifier re-hashes each manifest where the data lives before any pointer is filed. A corrupted file
  becomes a verify-mismatch observation.
- The workflow outcome is reported once, at campaign close.

Phase 2, EpiScience records (b35c944e)

- A `workflow_run` sample per campaign through the existing `workflow_runs` route, a child sample per run,
  observations for host or instrument readiness, and the small files `RUN.json` names as blobs over
  multipart.
- Bulk data is registered by pointer through the external-blob route (a0bb3631, migration 5043), and
  uploads stream once 50936136 lands.
- The records are cross-linked to the phase 1 gate claims.
