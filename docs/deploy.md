# Deploying EpiScience

The EpiScience binaries run from `/usr/local/bin`, installed by `root`, mirroring the
EpiGraph convention documented in `epigraph/docs/deploy.md`. Cargo's build output directory
is a **build cache, not a deploy target** — nothing in production runs out of it.

| Binary | systemd unit | Listens on |
|---|---|---|
| `/usr/local/bin/episcience-server` | `episcience.service` | `127.0.0.1:8092` (ELN; `EPISCIENCE_BIND_ADDR`:`EPISCIENCE_PORT`) |
| `/usr/local/bin/episcience-mcp-server` | `episcience-mcp.service` | `127.0.0.1:8093` (federated by `epigraph-mcp`) |
| `/usr/local/bin/episcience-worker` | `episcience-worker.service` | nothing (the synthesis queue, on the `episcience_worker` login) |
| `/usr/local/bin/episcience-maint` | `episcience-maint.service` + `episcience-maint.timer` (every 2 min, `tick`) | nothing (the `episcience_maint` login) |

## Listen address

`episcience-server` listens on `EPISCIENCE_BIND_ADDR:EPISCIENCE_PORT`.

- `EPISCIENCE_BIND_ADDR` is an IP literal and defaults to `127.0.0.1`.
- Every spelling of the wildcard address (`0.0.0.0`, `::`, and the IPv4-mapped `::ffff:0.0.0.0`) is
  **refused at boot**: the process exits non-zero before it touches the database. The address is
  canonicalised first, so an IPv4-mapped literal is judged (and bound) as the IPv4 address it maps. A client
  that cannot use loopback gets the one specific address it needs (for example a bridge interface
  address), never every interface.
- `EPISCIENCE_PORT` defaults to `8081`; production sets `8092`.

The MCP server listens on `EPISCIENCE_LISTEN` (production: `127.0.0.1:8093`, set in the unit). The same
wildcard rule applies at boot. The value must be `<IP literal>:<port>` (IPv6 in brackets), `localhost:<port>`
or `unix:/abs/path`; any other host name is refused. With `EPISCIENCE_ALLOW_UNAUTHENTICATED_HTTP` only a
loopback address, `localhost` or a unix socket is accepted.

On a TCP listener the MCP transport (rmcp) also checks every request's `Host` header, its DNS-rebinding
guard: it serves `localhost`, `127.0.0.1`, `::1`, the `EPISCIENCE_LISTEN` address and each entry of
`EPISCIENCE_MCP_ALLOWED_HOSTS` (on any port), and refuses any other `Host` with 403. A client that reaches
the listener by another name (a proxy's public name, a container network's service name) needs that name
in `EPISCIENCE_MCP_ALLOWED_HOSTS`. A unix-socket listener has no `Host` check.

## Required environment (names only)

| Variable | Server | MCP | Notes |
|---|---|---|---|
| `DATABASE_URL` | required | required | The `episcience_app` application login (a member of `epigraph_app` and `episcience_rw`), from the unit's `EnvironmentFile`: neither binary reads a `.env` file. A superuser, BYPASSRLS or maintenance-member login, or a role switch in the DSN, refuses boot. |
| `EPIGRAPH_SESSION_GUC_MODE` | optional | optional | `transaction` behind a transaction-mode pooler (the boot probe proves the choice). |
| `EPIGRAPH_JWT_JWKS` | optional | optional | The kernel's token-verification keys: the JWK Set its API serves at `/.well-known/jwks.json` once it signs EdDSA (`EPIGRAPH_JWT_SIGNING_KEY` on the kernel). Verify-only: neither binary can mint a token from it. A malformed set, or one holding a non-Ed25519 key, refuses boot. |
| `EPIGRAPH_JWT_SECRET` | required without `EPIGRAPH_JWT_JWKS` | required without `EPIGRAPH_JWT_JWKS` | The kernel's shared HS256 secret. Alone, it is the verifier (the configuration before the kernel signs EdDSA). Next to `EPIGRAPH_JWT_JWKS` it is only the **accept window** for HS256 tokens minted before the switch: remove it from both units once those have expired (and rotate it on the kernel), which closes the window. **No fallback**: with neither variable both binaries exit non-zero at boot; a set secret shorter than 32 bytes, or the kernel's committed development literal, refuses boot (the kernel's own `assert_production_secret` rule). |
| `EPISCIENCE_BIND_ADDR` | optional | - | Default `127.0.0.1`; every wildcard spelling refused. |
| `EPISCIENCE_PORT` | optional | - | Default `8081`. |
| `EPISCIENCE_LISTEN` | - | optional | Unset = stdio. `<IP>:port`, `localhost:port` or `unix:/path` = streamable HTTP; wildcards refused. |
| `EPISCIENCE_INPROCESS_WORKER` | retired | - | The in-process runner is deleted (`episcience-worker` is the only runner). Unset, empty or `0/false/off` is a harmless leftover, warned about at boot (remove it); `1/true/on`, or any other value, asks for the retired runner and refuses the server's boot. |
| `EPISCIENCE_MCP_ALLOWED_HOSTS` | - | optional | Comma-separated hostnames or `host:port` authorities the TCP MCP listener serves besides loopback and its listen address (see above). |
| `EPISCIENCE_BLOB_DIR`, `EPISCIENCE_MAX_UPLOAD_BYTES` | optional | optional | Both processes must agree on the blob directory. The MCP transport reads a request body of at most the base64 size of `EPISCIENCE_MAX_UPLOAD_BYTES` plus 1 MiB (never below 4 MiB), and answers a larger one with 413. |
| `EPISCIENCE_UPLOAD_TOKEN_KEY` | optional | optional | Out-of-band blob upload (MCP `attach_blob` upload mode, then `PUT /api/v1/eln/blobs/upload`). The HMAC key of the upload tokens: set the SAME value (at least 32 bytes) on both units. Unset or empty = off (MCP issues no token, the route answers 503); set but shorter than 32 bytes refuses boot. Tokens live at most 10 minutes (MCP issues them for 9, so the two units' clocks may differ by up to 60 s); rotating the key invalidates the outstanding ones. It does not turn figure uploads on. |
| `EPISCIENCE_FIGURE_UPLOAD_TOKEN_KEY` | optional | optional | Turns on `PUT /api/v1/eln/figures/upload` (MCP `attach_figure` with files declared for upload), a route that takes NO access token: a signed figure token, sent as `Authorization: Bearer`, is its whole authority. **Whoever holds this key can act as any agent on that route**: sign a token in that agent's name, then store files and attach them to claims wherever that agent may write. Keep it as closely as a token-signing key, on these two units only, and leave it unset unless the route is wanted. Unset or empty (default) = off: MCP issues no figure token, the route answers 503, and `attach_figure` still takes stored blobs and inline base64. To turn it on, set the SAME value (at least 32 bytes) on both units; a shorter value, or the value of `EPISCIENCE_UPLOAD_TOKEN_KEY`, refuses boot. Both units log at boot whether it is on. An upload whose body is not complete when its token expires is cut off (408). Figure tokens live at most 10 minutes and never longer than the MCP access token they were issued under; rotating or unsetting the key ends the outstanding ones. |
| `EPISCIENCE_SIGNING_KEY` | required to record observations | required to record observations | The Ed25519 seed the observations are signed with: 64 hex digits, the SAME value on both units (see "Signing key" below). Unset or empty = the server runs and refuses every observation (REST 503, an MCP error), so none is ever stored unsigned. A malformed or all-zero value, or a key registered as something other than an Ed25519 verifier, refuses boot. |
| `EPISCIENCE_UPLOAD_BASE_URL` | - | optional | The REST server's origin as an uploading client reaches it (e.g. `https://<eln host>`), put in front of `/api/v1/eln/blobs/upload` and `/api/v1/eln/figures/upload` in the upload URL MCP returns. Unset = the path alone. |
| `EPISCIENCE_MCP_ACCEPT_KERNEL_AUDIENCE_ON_CALL` | - | transition only | Unset/empty/`0/false/off` (default) = strict: `tools/call` needs an `aud = "episcience"` token. `1/true/on` = `tools/call` also accepts a kernel-audience (`aud = "epigraph-api"`) token, warned at boot; set it only while the deployed kernel gateway still forwards the caller's kernel token (before it exchanges tokens), then unset it. Any other value refuses boot. |
| `EPISCIENCE_ALLOW_UNAUTHENTICATED_HTTP` | - | dev only | Mutually exclusive with `EPIGRAPH_JWT_SECRET` and `EPIGRAPH_JWT_JWKS`; loopback or unix listener only. The server can initialize and list tools; **every `tools/call` is refused**. |

Refused by the request servers (boot exits non-zero, naming the variable, even when empty):
`MAINTENANCE_DATABASE_URL`, `EPISCIENCE_MIGRATION_DATABASE_URL`, `EPISCIENCE_MAINT_DATABASE_URL` and
`EPISCIENCE_WORKER_DATABASE_URL`. No privileged DSN, and no other EpiScience login's DSN, belongs in a
request-serving process's environment.

Refused by EVERY EpiScience binary (server, MCP, worker, maint, migrate), first, before anything else is
checked (boot exits non-zero, naming the variable, even when empty or not UTF-8): the retired service
client and service identity, `EPIGRAPH_CLIENT_ID`, `EPIGRAPH_CLIENT_SECRET`, `EPIGRAPH_SERVICE_TOKEN` and
`EPIGRAPH_SERVICE_AGENT_ID`. Nothing reads them: every write acts as the calling principal (requests) or
the job's principal (the worker), stage 6 writes the kernel PROV edges and events in process on the
synthesis owner's transaction, and no binary holds a kernel service credential. The one planned
exception is the experiment filer's phase-1 writer, which reads its own credential from a new variable,
never from these (see "`episcience-filer` (names only)" below).

Ignored with a warning at boot (remove them): `EPISCIENCE_INPROCESS_WORKER` when off, `EPIGRAPH_API_URL`. No longer
read: `EPIGRAPH_JWT_AUDIENCE` (validation is fixed, see below).

### Environment files and units

Each unit reads exactly one root-owned 0600 environment file of its own, holding its own login's DSN and
nothing privileged; no unit loads the checkout's `.env`:

| Unit | Environment file (example path) | DSN variable (login) |
|---|---|---|
| `episcience.service` | `/etc/episcience/server.env` | `DATABASE_URL` (`episcience_app`) |
| `episcience-mcp.service` | `/etc/episcience/mcp.env` | `DATABASE_URL` (`episcience_app`) |
| `episcience-worker.service` | `/etc/episcience/worker.env` | `EPISCIENCE_WORKER_DATABASE_URL` (`episcience_worker`) |
| `episcience-maint.service` (+ `.timer`) | `/etc/episcience/maint.env` | `EPISCIENCE_MAINT_DATABASE_URL` (`episcience_maint`) |
| none: `episcience-migrate`, run by the operator at deploy time | an operator-held 0600 file, never a unit's | `EPISCIENCE_MIGRATION_DATABASE_URL` (the migration owner) |

The token secret (`EPIGRAPH_JWT_SECRET`) belongs only in the server's and the MCP server's files. A secret
rotation writes those two files and restarts both units.

### Signing key

`EPISCIENCE_SIGNING_KEY` signs each observation's claim, its evidence row and the edge between them. The
author stays the caller; the signer (`signer_id` on all three) is EpiScience's own agent.

- Generate it once (`openssl rand -hex 32`) and write it to the server's and the MCP server's environment
  files only. Use a key of EpiScience's own, not the kernel's. Set it BEFORE installing binaries that
  need it: until then observations are refused.
- At boot each server looks the public half up in the kernel's `agents` table and registers it as the
  `software_agent` `episcience-signer` when it is new. The boot log names the agent and the public key.
- Rotating: replace the value in both files and restart both units. The new key gets its own agent;
  records signed with the old one keep verifying against the old agent's row, so never delete that row.
- Observations recorded before the key existed stay unsigned: signing them now would not show who recorded
  them. `docs/runbooks/label-unsigned-observations.sql` counts them and, on a second explicit run, labels
  their claims `legacy-unsigned`. It is a dry run by default and runs as the migration owner; its header has
  the two commands, and `label-unsigned-observations-undo.sql` takes the labels back.

### `episcience-worker` (names only)

| Variable | Notes |
|---|---|
| `EPISCIENCE_WORKER_DATABASE_URL` | Required, and the ONLY DSN it reads: the `episcience_worker` login (a member of `epigraph_app`, `episcience_rw`, `episcience_queue`). No `.env` file is read. |
| `EPIGRAPH_SESSION_GUC_MODE` | Optional; `transaction` behind a transaction-mode pooler (the boot probe proves the choice). |
| `EPISCIENCE_LLM_MODE` | The synthesis LLM: `claude_cli` (the `claude -p` CLI) or `anthropic` (the Messages API; read the note below first). Anything else, or `anthropic` without `ANTHROPIC_API_KEY`, runs the mock. |
| `EPISCIENCE_LLM_MODEL` | `claude_cli` mode: the model passed as `--model`. Unset or empty means `claude-sonnet-5-6`; the CLI's own default is never used. |
| `EPISCIENCE_CLAUDE_BIN` | `claude_cli` mode: the CLI's path or name on `PATH` (default `claude`). If it is not found, the worker logs a warning and runs the mock. Every call passes `--no-session-persistence`, so no session transcript is written; the CLI must know the flag (`<binary> --help` lists it; 2.1.354 does). |
| `EPISCIENCE_CLAUDE_TIMEOUT_SECS` | `claude_cli` mode: the time limit for one call, in seconds (default 180). |
| `EPISCIENCE_CLAUDE_WORKDIR` | `claude_cli` mode: an existing directory in which each call gets its own private working directory (unset or empty: the system's temporary directory). When it is set, in any mode, the worker refuses to start, naming the variable and what is wrong, unless it is a directory the worker can write to that, with every directory above it, is owned by root or the worker's user and not writable by group or others. Symbolic links are resolved first. A sticky directory of root's above it, such as `/tmp`, is accepted. The same is checked before each call, and a directory that has become unsafe fails the call. In production use the systemd runtime directory of `deploy/systemd/episcience-worker.service.d/claude-workdir.conf` ("The worker's runtime directory" below). |
| `EPISCIENCE_ANTHROPIC_TIMEOUT_SECS` | `anthropic` mode: the time limit for one call, in seconds (default 180). |
| `ANTHROPIC_API_KEY`, `ANTHROPIC_MODEL` | `anthropic` mode: the key (required) and the model. An unset or empty `ANTHROPIC_MODEL` means `claude-sonnet-5-6`. |
| `EPISCIENCE_EMBED_MODE`, `OPENAI_API_KEY`, `EPISCIENCE_EMBEDDING_MODEL`, `EPISCIENCE_COST_BUDGET` | The embedder and the cost budget (the server reads only the embedder ones, for its search route; use the same values). Without `EPISCIENCE_EMBED_MODE=openai` and a key the mock embedder runs: it logs a warning, and its vectors are stored under the model name `mock`, whatever `EPISCIENCE_EMBEDDING_MODEL` says. The budget is the most model calls one attempt at a synthesis may make (default 20); all its attempts together may make twice that (40). Reaching either limit fails the synthesis without a retry. A call counts unless the provider's answer shows that it served nothing for it. An attempt cut short by an outage, a usage limit or a transient error is retried only while the calls left cover a whole attempt (one per cluster and one for the narrative, so 13 for 12 clusters). A refinement child has its own limits, so a request with all three refinements makes at most 160 calls. |

An explicit model always wins over the default, so an environment file that names an older model keeps it.
In both real modes the worker's startup log line names the model in use.

**The worker's runtime directory.** `deploy/systemd/episcience-worker.service.d/claude-workdir.conf` is a
drop-in for the installed unit. systemd creates `/run/episcience-worker` (mode 0700, owned by the unit's
`User=`) at each start and removes it at each stop, and the drop-in sets `EPISCIENCE_CLAUDE_WORKDIR` to it.
A value in the unit's `EnvironmentFile=` wins over the drop-in, an empty one too: remove the variable from
`worker.env` first, and keep the value for the undo step.

`RuntimeDirectoryMode=` applies to every runtime directory of the unit, not only to this one. If the installed
unit has a `RuntimeDirectory=` of its own, that directory becomes 0700 too, and other users can no longer open
it. Look before the first install, and do not install the drop-in as it is if the command prints a line:

```sh
systemctl cat episcience-worker.service | grep '^[[:space:]]*RuntimeDirectory'
```

From the checkout, as root:

```sh
install -D -o root -g root -m 0644 deploy/systemd/episcience-worker.service.d/claude-workdir.conf /etc/systemd/system/episcience-worker.service.d/claude-workdir.conf
systemctl daemon-reload
systemctl restart episcience-worker.service
grep -z '^EPISCIENCE_CLAUDE_WORKDIR=' /proc/$(systemctl show -p MainPID --value episcience-worker.service)/environ | tr '\0' '\n'
journalctl -u episcience-worker.service -n 20 --no-pager
```

The `grep` must print `EPISCIENCE_CLAUDE_WORKDIR=/run/episcience-worker`; another value, or an empty one, comes
from the environment file. The journal must show the worker connecting to PostgreSQL and no `ERROR` after it:
right after a restart systemd calls the unit active even when the worker is about to refuse.

To undo it, remove the installed file, put back the value taken out of `worker.env` if there was one, then
`daemon-reload` and restart. Without a value the calls use the system's temporary directory again.

**Usage limits and outages.** When the model can serve no request (HTTP 429; in `claude_cli` mode also no
connection, a failed sign-in or a server error), the worker puts the job back with its attempt returned, sets
its synthesis back to `pending`, and claims no job for 1 minute, then 2, up to 15. The log line is
`the model is unavailable; job put back and claiming paused`. A job still ends `failed: expired` 24 hours
after it was created. This needs migration 5046; without it such a job uses its attempts, as before.

**`anthropic` mode cannot read this model's answers yet.** Claude Sonnet 5.6 always thinks, so its response
can start with a thinking block, and the LLM client at the current kernel pin reads only the first block (it
then fails with "No text content in Anthropic response"). It also allows 4096 output tokens, which thinking
counts toward. The mode needs a kernel bump that includes the client fix (`docs/kernel-pin.md`); until then
use `claude_cli`.

It refuses to start when any of `MAINTENANCE_DATABASE_URL`, `EPISCIENCE_MIGRATION_DATABASE_URL`,
`EPISCIENCE_MAINT_DATABASE_URL`, `DATABASE_URL` or a retired service variable (above) is set (even empty,
or to a value that is not UTF-8), and
on a privileged or switched session: a role switch at connect time (`options=-c role=…`, a per-role default),
or a login from which a superuser, a BYPASSRLS role or the kernel maintenance role is reachable by
membership. `episcience-maint` applies the same check. Its sessions carry `application_name=episcience-worker`. It stops between jobs on
SIGTERM, so the unit's `TimeoutStopSec` should cover one synthesis; a job killed mid-stage stays `running`
until its lease is out (10 minutes, renewed while the job runs) and is then claimed again, one attempt used.
A job whose third and last attempt records no result before its claim runs out ends `failed` with its synthesis.

A worker session waits at most 10 seconds for a lock (`lock_timeout`, set at connect time unless the DSN sets it;
the queue's claim and finish calls: 1 second). A stage that meets a longer one fails, and its job is tried again.

**Turns, limits and prerequisites.** The worker takes the callers' jobs in turn: the next job is one of the
caller whose last turn is longest ago (best effort when two claims run at the same moment). A caller may have 50
jobs open (queued or running), counted over the jobs its own session can see; a request over that is refused (409,
or the MCP tool's error) until one ends. The refinement of a rejected synthesis is not held to the limit. A synthesis may name at most 10 prerequisites; its job
waits until theirs have ended, and the narratives of those that completed are given to its compose step. A
prerequisite that failed holds nothing back and adds no text. A job still waiting 24 hours after it was created
ends `failed: expired`.

### `episcience-maint` (names only)

`EPISCIENCE_MAINT_DATABASE_URL` only (the `episcience_maint` login); it refuses `DATABASE_URL`, the
migration, kernel-maintenance and worker DSN variables and the retired service variables. `episcience-maint tick` runs the
narrowing sweep and then the blocked-row check: exit 0 when nothing is blocked, **exit 3** when the sweep
could not narrow a row (each named on stderr; each audited as `episcience.maint.sweep_blocked`). Treat exit
3 as an alert (the unit's `OnFailure=` hook); it repeats every run until an operator remedies the row: for a
public sample blocked by another owner's public child, a privileged session detaches the child
(`parent_sample_id = NULL`) or re-owns it; the next tick then narrows the sample. For a protocol version, see
"The protocol versions (5052)".

### `episcience-filer` (names only)

Phase 0 (shadow mode, `docs/experiment-filer.md`) has no unit and no place in the promote step yet. It reads
`EPISCIENCE_FILER_ROOT`, `EPISCIENCE_FILER_JOURNAL` and `EPISCIENCE_FILER_POLL_SECS`, no DSN and no
credential, and refuses the retired service variables like every binary.

The credential source of its phase-1 writer is **`EPISCIENCE_FILER_CREDENTIALS_FILE`**: the absolute path
of a 0600 file, owned by the filer unit's own user, holding the `client_id` and `client_secret` of the
filer's kernel `service` OAuth client (the allowlisted service-client path, `docs/experiment-filer.md`,
phase 1). The writer exchanges them for a kernel token with the `client_credentials` grant.

- **Only the filer process reads it.** The variable belongs only in the filer's own environment file
  (for example `/etc/episcience/filer.env`), and the credential file must not be readable by any other
  unit's user. No other EpiScience binary reads the variable or the file. None refuses the variable at
  boot either, so keeping it out of the other units' environment files is an operator rule: check it
  with the names-only review of every environment file.
- **It is not a retired service variable.** `EPIGRAPH_CLIENT_ID`, `EPIGRAPH_CLIENT_SECRET`,
  `EPIGRAPH_SERVICE_TOKEN` and `EPIGRAPH_SERVICE_AGENT_ID` stay refused by every binary, the filer
  included: never put the filer's client id or secret in them.
- The secret lives only in that file: never in an environment variable, a unit file, a repository or a
  chat. Rotating it means a new client secret written to the file and a filer restart.

## Accepted tokens

Both surfaces accept only kernel-minted HS256 access tokens with `iss = "epigraph"` and an unexpired `exp`
(zero leeway). REST accepts only `aud = "epigraph-api"` (clients call it directly with kernel tokens). The MCP
listener accepts `aud = "epigraph-api"` or `aud = "episcience"`, and records which (below).

- REST: the token must carry `agent_id` (else 401 `principal_required`). `GET`/`HEAD` need `claims:read`;
  every other method needs `claims:write` (else 403 `insufficient_scope`).
- MCP: every HTTP request needs a valid token, but `agent_id` is required only for `tools/call`, so the kernel
  gateway's discovery session (a principal-less service token) can still initialize and list tools.
  `tools/call` also requires `aud = "episcience"`: the short-lived token the kernel gateway obtains for the
  caller by RFC 8693 token exchange. A kernel-audience token can initialize and list tools but not call one,
  unless `EPISCIENCE_MCP_ACCEPT_KERNEL_AUDIENCE_ON_CALL` is set (deploy transition only). Read tools
  (`recall_synthesis`, `get_synthesis`, `list_syntheses`, `list_countersignatures`, `list_figures`) need `claims:read`; write tools
  (`synthesize`, `wiki_generate_article`, `propose_protocol`, `add_observation`, `countersign`, `attach_blob`,
  `register_external_blob`, `attach_figure`) need `claims:write`.
  A stdio session has no token and can only list tools. An HTTP session is bound to the caller (OAuth client and
  agent) that opened it; another caller's token on that session id is answered as an unknown session.
- Every write is authored by the token's `agent_id`. A body field naming a different agent is refused, and a
  write that targets an existing sample requires the caller to have prepared it (404 otherwise). A new
  synthesis may name as parent or prerequisite only syntheses the caller can read (404 otherwise, the same
  answer as for an id that does not exist).

## Build and promote

Schema first, binaries second: the binaries refuse to start on a database whose
EpiScience schema is behind them (see "Tenancy contract" below).

The schema is applied ONLY by `episcience-migrate` (never by hand with `psql`: its ledger,
`episcience_meta._sqlx_migrations`, records every version with its checksum, and `verify` is the deploy
guard). The files under `migrations/legacy/` are history and run by nothing.

```bash
cd <checkout>
env CARGO_TARGET_DIR=<target dir> CARGO_BUILD_JOBS=2 SQLX_OFFLINE=true \
    nice -n 10 cargo build --release --locked --bin episcience-server --bin episcience-mcp-server \
    --bin episcience-migrate --bin episcience-maint --bin episcience-worker

# Schema. episcience-migrate reads ONLY EPISCIENCE_MIGRATION_DATABASE_URL (the
# migration credential, never a runtime one) and refuses while DATABASE_URL is set.
env -u DATABASE_URL EPISCIENCE_MIGRATION_DATABASE_URL=... \
    <target dir>/release/episcience-migrate run
env -u DATABASE_URL EPISCIENCE_MIGRATION_DATABASE_URL=... \
    <target dir>/release/episcience-migrate verify   # non-zero = stop
# When `run` applied 5047, stop the worker before it (see "The queue leases (5047)"); when it applied 5050, run
# `episcience-maint tick` between the two (see "The parent locks (5050)"), and the same for 5052 (see "The protocol
# versions (5052)"). 5051, 5054 and 5056 to 5059 need neither. One `run` applies every pending version.

# Promote. This install step is REQUIRED — a rebuild alone changes nothing in production.
for b in episcience-server episcience-mcp-server episcience-migrate episcience-maint episcience-worker; do
    sudo -n install -m 0755 <target dir>/release/$b /usr/local/bin/$b
done

# The MCP server first, then the server, then the worker (the maintenance timer
# picks up its binary at its next tick).
sudo -n systemctl restart episcience-mcp episcience episcience-worker
```

`CARGO_BUILD_JOBS=2` and `nice` are deliberate: this host has 7.6GB RAM and builds have OOMed
the running prod services. Keep them.

## Verify

```bash
systemctl is-active episcience episcience-mcp episcience-worker
curl -sS 127.0.0.1:8092/health         # {"service":"episcience-eln","status":"healthy",...}
ss -ltn '( sport = :8092 )'             # must show 127.0.0.1:8092 only (or the one address you configured)
sudo -n ls -l /proc/$(systemctl show episcience -p MainPID --value)/exe   # must be /usr/local/bin/...
```

Unauthenticated `GET /` returns **401** — that is a healthy response, not a failure. Use `/health`
for an unauthenticated check.

## Tenancy contract

Both binaries check tenancy contract v4 (`docs/tenancy-contract.md`) right after connecting to the
database and before serving. The journal then shows either `tenancy contract v4 probe OK` or
`tenancy contract v4 probe failed: <item>: expected …; …` followed by a non-zero exit. A refusal
means the kernel no longer provides an object EpiScience relies on (a revoked grant, a missing
function), migration 5033 was never applied to the database (item `S1`), or the database login the
process uses does not inherit the kernel application role's privileges (item `S2`: a missing
`GRANT epigraph_app TO <login>`, or a NOINHERIT grant); fix that, never the check. The probe does not show whether the later migrations are applied (5054, for example):
`episcience-migrate verify` does, so it must exit 0 before the binaries are installed.

## Tenancy columns (5034, 5035): an expand, a data step, a contract

The ownership pair is added nullable (5034), legacy rows are re-owned by an
audited one-shot, then the pair becomes mandatory (5035). The order is
strict; each step is a checkpoint:

```sh
episcience-migrate run --to 5034                 # expand (nothing enforced)
# install the new server + MCP binaries (they declare every pair they write)
episcience-maint backfill-owners --principal <operator principal> --dry-run \
    --manifest <private path>/backfill-<ts>.json [--expect-group <group>]
# review the manifest, then:
episcience-maint backfill-owners --principal <operator principal> --apply \
    --manifest <private path>/backfill-applied-<ts>.json [--expect-group <group>]
episcience-migrate run                            # contract (5035)
episcience-migrate verify
```

`episcience-maint` reads only `EPISCIENCE_MAINT_DATABASE_URL` (the
`episcience_maint` login, which holds no table privilege: the maintenance-owned
definers are its whole authority), refuses a superuser / BYPASSRLS /
kernel-maintenance session and any other DSN variable. The principal is always
an argument. The new binaries refuse to boot on a schema without the tenancy
columns (they run on 5034 alone, which the order above needs).

Rollback, in this order (the previous binary cannot decode the `group`
vocabulary, and one undecodable row fails a whole list):

1. stop the new server and MCP units;
2. if 5035 was applied: `docs/runbooks/5035-undo.sql` (compensating SQL);
3. optionally `episcience-maint backfill-owners --reverse <applied manifest>`
   (it accepts only the manifest an applied run recorded);
4. `docs/runbooks/e1c-rollback-vocabulary.sql` (`group` -> `private` for
   syntheses). It first prints how many `group` rows sit in samples,
   protocols, blobs and countersignatures: the previous binary reads those
   tables without an ownership filter, so every such row becomes readable by
   every token holder. Decide on them (delete, keep, or do not roll back)
   before step 5;
5. install and start the previous binaries.

## Row security and the definer set (5036, 5037)

```sh
episcience-migrate run                        # 5036 (row security, policies, grants), 5037 (definers)
episcience-migrate backfill-signature-hashes  # link hashes of countersignatures written without one
episcience-migrate verify                     # must exit 0
# install the new binaries and restart, then:
episcience-migrate backfill-signature-hashes  # rows the previous binary wrote in between
episcience-migrate verify                     # must exit 0
```

`verify` saying `countersignature(s) carry no link hash` means: run
`backfill-signature-hashes`, then `verify` again. A link hash that `is not the
hash of its signature`, or one that `chains on a hash no countersignature of
its claim carries`, is a stop: a writer stored a wrong link; investigate
before going on. Run the backfill and `verify` again after any
`e1e-undo.sql` / `episcience-migrate run` cycle (the previous binary writes
no link hash).

Nothing changes for the running processes (they are still privileged); the
kernel application role loses write access to the EpiScience tables. Both
migrations set a 5 s lock timeout: if a long transaction holds one of the
tables, `run` fails with nothing applied; run it again (or stop the
EpiScience units for the step).

If `verify` names a grantee outside the matrix (a login that held privileges
on these tables before, through default privileges), first find out whether
anything uses that login (a report, an export, a non-superuser logical dump:
under forced row security such a login already reads only public rows, and a
non-superuser dump of these tables fails), decide per grantee, then revoke
its privileges on the named tables as the migration owner and run `verify`
again: any login with a table privilege could stamp any group.

Rollback, while every EpiScience process still runs on the privileged
connection: `docs/runbooks/episcience-rls-undo.sql` (row security off, the
pre-5036 grants back; `verify` refuses while it is in effect), and
`docs/runbooks/episcience-rls-redo.sql` to re-apply. To roll back further
than 5036: `docs/runbooks/e1e-undo.sql` (5037 and 5036 removed, their
ledger rows too; `episcience-migrate run` re-applies them), then
`docs/runbooks/5035-undo.sql`, which refuses (changing nothing) while E1e is
recorded, and when the data holds a row a re-apply of 5035 would refuse: roll
forward in that case.

## The worker split (5038, 5039)

```sh
episcience-migrate run      # 5038 (the insert-time signature-hash guard), 5039 (the blocked-row detector)
episcience-migrate verify   # must exit 0
# install the four binaries; install the worker and maintenance units DISABLED;
# set EPISCIENCE_INPROCESS_WORKER=0 for the server and restart it; then
systemctl enable --now episcience-worker.service episcience-maint.timer
# remove EPIGRAPH_CLIENT_ID / EPIGRAPH_CLIENT_SECRET from every EpiScience environment
# and restart the server and the MCP server
```

(Historical: from the cleanup batch the in-process runner is gone (its switch is only judged: `0` is a
warned leftover, `1` refuses the server's boot), and the retired client variables refuse boot; see "The
detach and cleanup" below.)

From here the synthesis queue, the stage-6 outbox retries and the staleness rechecks run in
`episcience-worker`, each synthesis stamped as its own principal (`synthesis_jobs.principal_id`), and the
maintenance timer narrows what stopped being publishable. Rollback (with the worker-split server binary
only: from the application-login switch on, the server has no in-process runner and refuses
`EPISCIENCE_INPROCESS_WORKER=1`): stop the worker and the timer, set `EPISCIENCE_INPROCESS_WORKER=1` (or
unset) and restart the server; further back,
`docs/runbooks/e1f-undo.sql` (the worker and the timer stopped) removes 5038 and 5039 and their ledger rows,
and `docs/runbooks/e1e-undo.sql` refuses until it has run.

## The application-login switch (no migration)

```sh
# the server and the MCP server move to their own environment files, each holding the
# episcience_app DSN as DATABASE_URL, EPIGRAPH_JWT_SECRET, and the non-secret settings
# above (blob directory, bind/port or listener, the embedder variables the search route
# uses, the upload cap); no MAINTENANCE_DATABASE_URL, no migration DSN, no worker or maintenance
# login DSN, no client variables
# install both binaries; restart the MCP server first, then the server
```

Every request now runs on a session stamped as its caller (see `docs/tenancy-contract.md`,
"The request path"). Rollback: point the units back at the previous environment and the previous
binaries; row security stays installed, and the previous binaries' privileged sessions bypass it, so a
rollback never opens more than before the switch.

## The detach and cleanup (5040)

```sh
episcience-migrate run      # 5040: drops the legacy edges_shared_evidence trigger on the kernel's
                            # edges table and its function (a no-op where they never existed)
episcience-migrate verify   # must exit 0
# before installing: remove every retired service variable (EPIGRAPH_CLIENT_ID,
# EPIGRAPH_CLIENT_SECRET, EPIGRAPH_SERVICE_TOKEN, EPIGRAPH_SERVICE_AGENT_ID) from every
# EpiScience environment file and unit (each now refuses boot), and the leftover
# EPISCIENCE_INPROCESS_WORKER (off: warned; asking for the runner: the server refuses)
# and EPIGRAPH_API_URL; names-only check afterwards
# install the five binaries; restart the MCP server, the server, the worker
```

5040 takes an exclusive lock on the kernel's `edges` table for the drop, with a 5 s lock timeout: on a
busy table `run` fails with nothing applied; run it again. Effect: the kernel no longer derives
`shared_evidence` factors from `analysis --provides_evidence--> claim` edges (EpiScience's legacy trigger
did); existing factor rows are untouched. Rollback, on an explicit decision only:
`docs/runbooks/5040-undo.sql` un-records 5040 (it refuses unless 5040 is recorded, and while a later
version is). It does not put the trigger back: the application role may not write `factors` since kernel
migration 217, so with the trigger in place the second evidence edge from one analysis would fail. The
previous binaries need none of the retired
variables: their server and MCP server warn about them and their worker refuses the client ones, so the
environment cleaned for this step boots them unchanged.

## The wiki_article skill name (5041)

```sh
episcience-migrate run      # 5041: widens syntheses_skill_name_known to 'wiki_article'
episcience-migrate verify   # must exit 0
```

5041 re-adds one CHECK on `syntheses` (an exclusive lock while it validates the existing rows, 5 s lock
timeout: on a busy table `run` fails with nothing applied; run it again). No row changes. Rollback, on an
explicit decision only: `docs/runbooks/5041-undo.sql` narrows the CHECK back to the five earlier skills
and un-records 5041 (it refuses unless 5041 is recorded, while a later version is recorded, and while any
`wiki_article` synthesis exists). It is the step before `5040-undo.sql`, which refuses while 5041 is
recorded.

## The wiki article columns (5042)

```sh
episcience-migrate run      # 5042: syntheses.seed_theme_id + syntheses.wiki_key, two CHECKs, the page index
episcience-migrate verify   # must exit 0
```

5042 adds two nullable columns to `syntheses` (no row changes), two CHECKs and a partial index (an exclusive
lock while it validates, 5 s lock timeout: on a busy table `run` fails with nothing applied; run it again).
The previous binary reads `syntheses` by column name, so it runs unchanged on the widened table. The reverse
does not hold: the 5042+ binaries write both columns for every synthesis, not only wiki ones (the worker's
refinement-child INSERT copies them from the parent; `wiki_generate_article` sets them), so they fail on a
table without them. Rollback, on an explicit decision only, in this order:

1. install the pre-5042 binaries and restart the MCP server, the server and the worker;
2. then run `docs/runbooks/5042-undo.sql`: it drops the index, both CHECKs and both columns, and
   un-records 5042 (it refuses unless 5042 is recorded and while a later version is recorded).

Running step 2 while a 5042+ binary is still installed breaks it: every Stage 6 rejection then fails to
spawn its refinement child (`column "seed_theme_id" does not exist`) and every `wiki_generate_article`
call fails. The undo discards every wiki article's page key: the articles stay, but the wiki registry no
longer finds them until they are regenerated. It is the step before `5041-undo.sql`, which refuses while
5042 is recorded.

## The external-blob columns (5043)

```sh
episcience-migrate run      # 5043: blobs.storage, location_uri, hash_algorithm, is_manifest + the verification record, nine CHECKs
episcience-migrate verify   # must exit 0
```

5043 adds eight columns to `blobs` (every existing row becomes `local`, `blake3`, not a manifest, never
verified; no row is rewritten) and nine CHECKs (an exclusive lock while they validate, 5 s lock timeout: on a
busy table `run` fails with nothing applied; run it again). Run it BEFORE installing the 5043+ binaries: they
read the new columns on every blob request. The previous binary names its columns, so it runs unchanged on
the widened table while no external blob exists.

A pre-5043 binary must NEVER serve a database that holds an external blob. It reads every row as a local
blob, so its download and verify routes read `EPISCIENCE_BLOB_DIR` by the hash the registering caller
DECLARED: that caller could read another tenant's local bytes of that hash, or learn that they exist.
Rollback, on an explicit decision only, in this order:

1. delete (or export) every external blob, deliberately, then confirm none is left. Count them AS THE
   MIGRATION OWNER in a session that sees every row: `blobs` has FORCE ROW LEVEL SECURITY, so any other
   session (an application or read-only login) sees only public rows and its own groups' rows and can read
   0 while another tenant's external blob exists. Proceed only when the first column is `t` and the second
   is `0`:

   ```sql
   SELECT public.epigraph_bypass() OR r.rolsuper OR r.rolbypassrls AS sees_every_row,
          (SELECT count(*) FROM blobs WHERE storage <> 'local') AS external_blobs
     FROM pg_roles r WHERE r.rolname = current_user;
   ```
2. install the pre-5043 binaries and restart the MCP server, the server and the worker;
3. then run `docs/runbooks/5043-undo.sql`: it drops the nine CHECKs and the eight columns and un-records
   5043 (it refuses a session that cannot see every row, unless 5043 is recorded, while a later version is
   recorded, and while any external blob exists).

It is the step before `5042-undo.sql`, which refuses while 5043 is recorded.

## Deleting a completed synthesis (5048)

```sh
episcience-migrate run      # 5048: a deleted synthesis may keep its text (two CHECKs on syntheses)
episcience-migrate verify   # must exit 0
```

No row changes. It takes a short lock on `syntheses` and reads the table once to check the new rules (5 s lock
timeout: if `run` fails, nothing was applied; run it again). Until it is applied,
`DELETE /api/v1/eln/syntheses/{id}` fails for a completed synthesis; the previous binaries run unchanged on the
migrated database, but let a reader of a deleted synthesis still open it by id. Rollback, on an explicit decision
only: `docs/runbooks/5048-undo.sql`, the step before `5047-undo.sql`. It refuses while a deleted synthesis still
carries its text: decide about those rows first.

## Recomputing the search vectors

Search compares a query with the vector stored for each synthesis, and two vectors compare only when the same
model embedded the same kind of text. After a deploy that changes what is embedded (the vector now covers the
start of the narrative past its title, up to 1,000 bytes), or after a change of embedder, recompute the stored
ones. Nothing does this automatically. Run it as the migration owner, once the new worker and servers are running,
with the worker's embedder variables set:

```sh
episcience-migrate recompute-embeddings           # counts, by stored model name; writes nothing
episcience-migrate recompute-embeddings --apply   # one embedder call per complete synthesis
```

It refuses the mock embedder. A run that stops part way keeps what it wrote; run it again. A vector stored under
a real model's name before this version may be a mock one (both had the same name), so recompute them all.

## Contract v3: workflows and runs (5056)

Before `run`, as the migration owner, run the read-only check. It lists what the database lacks for 5056 and 5057
(keys, columns, row security, grants, owners; the kernel at migration 426 or later) and must return no row. It is
written for a database at 5054: once 5056 is applied, `key protocols_supersedes_fkey under that name` and
`no workflow_id or run_samples yet` are listed, and only those two may be:

```sh
psql -X -v ON_ERROR_STOP=1 -f docs/runbooks/5056-check.sql
```

```sh
episcience-migrate run      # 5056: protocols may name a workflow, runs may name samples
episcience-migrate verify   # must exit 0
```

No row changes. It takes short locks on `protocols`, `samples` and the two kernel tables (5 s lock timeout: if `run`
fails, nothing was applied; run it again). The previous binaries run on it; their own `episcience-migrate verify`
refuses the version. The new server, MCP server and worker check C16 and C18 at boot and refuse a kernel without them,
so run the check above before installing them too. Rollback, on an explicit decision only:
`docs/runbooks/5056-undo.sql`, the step before `5054-undo.sql`; it refuses while a protocol names a workflow, a run
names a sample, or a protocol's predecessor is gone. Then use a pre-5056 `episcience-migrate`.

## Contract v4: the id of a protocol (5057)

```sh
episcience-migrate run      # 5057: a protocol's id never changes and is not given to another
episcience-migrate verify   # must exit 0
```

One `run` applies 5056 and 5057 when both are pending; the check above covers both. `run` refuses, naming `C16` or
`C18`, on a kernel without row security on `workflows` or `claims`, without the two `uuid` columns, or without the
privileges on `claims`, and then 5057 is not applied. The new server, MCP server and worker check the same at boot. No
row changes. It takes a short lock on `protocols` (5 s lock timeout: if `run` fails, nothing of 5057 was applied; run it
again). The previous binaries run on it; their own `episcience-migrate verify` refuses the version.

From 5057 on a protocol is written, and deleted by itself, only in a READ COMMITTED transaction (the default, and what
every binary uses). A delete of a workflow has no such limit.

A protocol names only a workflow of its own group from then on. Protocols stored before stay as they are and do not
stop `run`. This read-only script lists the ones that name another group's workflow, before or after 5057. Run it as the
migration owner, and again after any workflow is given to another group:

```sh
psql -X -v ON_ERROR_STOP=1 -f docs/runbooks/5057-protocol-owners.sql
```

Deleting a workflow deletes every protocol that names it, older ones of other groups included. To detach a listed
protocol from its workflow, as the migration owner, in one statement:

```sql
UPDATE protocols SET visibility = 'group', workflow_id = NULL WHERE id = '<protocol_id>';
```

Then run `episcience-maint tick`, which narrows its later versions too, and `episcience-migrate verify`.

Rollback, on an explicit decision only: `docs/runbooks/5057-undo.sql`, the step before `5056-undo.sql`; then use a
pre-5057 `episcience-migrate`. It touches no row.

## The widening guard on blobs, and its locks (5059)

```sh
episcience-migrate run      # 5059: a blob is made public under the rule of the other tables
episcience-migrate verify   # must exit 0
```

Order: `run`, then `verify`, then the new binaries. The previous binaries run on it, and the new ones run without it; the
previous `episcience-migrate verify` refuses the version.

No row changes. It takes a short lock on `blobs` (5 s lock timeout: if `run` fails, nothing of 5059 was applied; run it
again). No service makes a blob public after it is written, except with its sample. In SQL, first run
`SELECT set_config('episcience.allow_widen', 'yes', true);` in the same transaction; a blob of a sample follows its
sample and is not changed by itself.

A row is made public only while nothing changes the rows it depends on (a synthesis: its parent and prerequisites; a
sample: its parent; a protocol: the one it supersedes). If one of them is being changed, the statement fails at once with
`55P03`, and `PATCH /api/v1/eln/syntheses/{id}/visibility` answers 503 "try again later": repeat it.

`verify` now compares every trigger on the EpiScience tables (`migrations/tenancy_triggers.fingerprint`) and every
`episcience_*` function with what the migrations define. It names each one that is missing, disabled or different, a
trigger on these tables that no migration creates, and a function whose owner is neither the migration owner nor a
superuser. Nothing is changed: if it names one, find out who changed it, then put back the statement of the migration
that defines it, or drop the extra trigger. The trigger lines
are as Postgres prints them, so after a change of the Postgres major version look at the lines before the triggers.

Rollback, on an explicit decision only: `docs/runbooks/5059-undo.sql`, the step before `5058-undo.sql`; then use a
pre-5059 `episcience-migrate`. It touches no row.

## The widening guard on protocols (5058)

```sh
episcience-migrate run      # 5058: a protocol is made public under the rule of samples and syntheses
episcience-migrate verify   # must exit 0
```

Order: `run`, then `verify`, then the new binaries. `verify` names a widening guard that is missing or disabled, on
`protocols`, `samples` and `syntheses`; before `run` it refuses with "version 5058 is embedded but not recorded
(pending)". The services do not check for 5058 when they start.

No row changes. It takes a short lock on `protocols` (5 s lock timeout: if `run` fails, nothing of 5058 was applied; run
it again). The previous binaries run on it, and the new ones run without it; the previous `episcience-migrate verify`
refuses the version. No service makes a protocol public after it is written. In SQL, first run
`SELECT set_config('episcience.allow_widen', 'yes', true);` in the same transaction; the protocol it supersedes must be
public. A version whose predecessor went with its workflow stays `group`. A new protocol may be public from the start,
except a version of a `group` protocol, which is stored as `group`.

A job whose last attempt recorded no result now ends with "the job's last attempt did not record a result in time".
Reasons stored before stay as they are.

Rollback, on an explicit decision only: `docs/runbooks/5058-undo.sql`, the step before `5057-undo.sql`; then use a
pre-5058 `episcience-migrate`. It touches no row.

## The live worklist (5054)

```sh
episcience-migrate run      # 5054: the owner worklist follows the kernel's live memberships
episcience-migrate verify   # must exit 0
```

Before `run`: the database must hold kernel migration 236 or later. `run` refuses otherwise, naming `C20`, and
applies nothing; the new binaries refuse to start on such a kernel for the same reason. No row changes, and the
previous binaries run on it; their own `episcience-migrate verify` refuses the version. Afterwards the worker also
rechecks, and writes pending PROV edges for, syntheses whose job principal writes the owner group through a role.

Rollback, on an explicit decision only: `docs/runbooks/5054-undo.sql`, the step before `5052-undo.sql`; then use a
pre-5054 `episcience-migrate`.

## The protocol versions (5052)

Before `run`, as the migration owner in a session that sees every row, list the public versions of a `group`
protocol; the tick makes each one `group`, and the versions after it. `sees_every_row` must be true:

```sql
BEGIN READ ONLY;
SELECT public.episcience_session_is_privileged() AS sees_every_row;
WITH RECURSIVE v (id, supersedes, owner_group_id) AS (
  SELECT x.id, x.supersedes, x.owner_group_id FROM protocols x JOIN protocols p ON p.id = x.supersedes
   WHERE x.visibility = 'public' AND p.visibility <> 'public' UNION
  SELECT x.id, x.supersedes, x.owner_group_id FROM protocols x JOIN v ON v.id = x.supersedes WHERE x.visibility = 'public'
) SELECT * FROM v;
COMMIT;
```

The order is run, tick, verify, as for 5050:

```sh
episcience-migrate run      # 5052: a version follows the protocol it supersedes; the sweep and verify check it
episcience-maint tick       # narrows the public versions of group protocols
episcience-migrate verify   # must exit 0
```

No row changes in the migration and the previous binaries run on it; their own `episcience-migrate verify` refuses
the version.

**Exit 3 naming a `protocol`:** the tick could not narrow that version. The versions after it wait for it and are not
named. No rule of the data model refuses this change, so something outside the migrations does. As the migration
owner, read the cause from the last audit row of the version:

```sql
SELECT created_at, details->>'sqlstate' AS sqlstate, details->>'error' AS error FROM security_events
 WHERE event_type = 'episcience.maint.sweep_blocked' AND details->>'protocol_id' = '<protocol id>'
 ORDER BY created_at DESC LIMIT 1;
```

Remove the cause: end the session that holds the row (55P03, 40P01), restore the grant of `epigraph_maintenance`
(42501), or repair the trigger or constraint the text names, which was added outside the migrations. The next tick
then narrows the version and the ones after it, and exits 0. If the version has no such audit row, its predecessor
changed while the tick ran, and the next tick narrows it. Do not detach or re-own the version: a sample may need that,
a protocol does not.

Rollback, on an explicit decision only: `docs/runbooks/5052-undo.sql`, the step before `5051-undo.sql`; then use a
pre-5052 `episcience-migrate`. Rows already narrowed stay narrowed.

## The attach locks (5051)

```sh
episcience-migrate run      # 5051: an attach locks a parent of another group, through a definer
episcience-migrate verify   # must exit 0
```

No row changes in the migration and the previous binaries run on it; their own `episcience-migrate verify` refuses
the version. The new server and MCP call the lock helper when they attach figures, so 5051 goes in before them.
`run` refuses while `epigraph_maintenance` has no UPDATE on `public.claims` (the kernel grants it); if
the kernel ever revokes it, every attach to a claim is refused until it is granted again. While an
attach is open, a write of the claim it names waits for it, and the reverse. Rollback, on an explicit decision
only: the previous server and MCP first, then `docs/runbooks/5051-undo.sql`, the step before `5050-undo.sql`; then use
a pre-5051 `episcience-migrate`.

## The parent locks (5050)

Before `run`, as the migration owner in a session that sees every row, count the derived rows whose pair is not
their parent's. `sees_every_row` must be true, or the counts mean nothing. After 5050,
`verify` refuses while there are any, and refuses a session that does not see every row. This works on a database
at 5036 or later:

```sql
BEGIN READ ONLY;
SELECT public.episcience_session_is_privileged() AS sees_every_row;
SELECT child, parent_visibility, visibility, count(*) FROM (
  SELECT 'synthesis_clusters', p.owner_group_id, p.visibility, x.owner_group_id, x.visibility FROM synthesis_clusters x JOIN syntheses p ON p.id = x.synthesis_id UNION ALL
  SELECT 'synthesis_embeddings', p.owner_group_id, p.visibility, x.owner_group_id, x.visibility FROM synthesis_embeddings x JOIN syntheses p ON p.id = x.synthesis_id UNION ALL
  SELECT 'synthesis_staleness_events', p.owner_group_id, p.visibility, x.owner_group_id, x.visibility FROM synthesis_staleness_events x JOIN syntheses p ON p.id = x.synthesis_id UNION ALL
  SELECT 'synthesis_provo_edges', p.owner_group_id, p.visibility, x.owner_group_id, x.visibility FROM synthesis_provo_edges x JOIN syntheses p ON p.id = x.synthesis_id UNION ALL
  SELECT 'synthesis_claim_membership', p.owner_group_id, p.visibility, x.owner_group_id, x.visibility FROM synthesis_claim_membership x JOIN syntheses p ON p.id = x.synthesis_id UNION ALL
  SELECT 'synthesis_jobs', p.owner_group_id, p.visibility, x.owner_group_id, x.visibility FROM synthesis_jobs x JOIN syntheses p ON p.id = x.id UNION ALL
  SELECT 'sample_claims', p.owner_group_id, p.visibility, x.owner_group_id, x.visibility FROM sample_claims x JOIN samples p ON p.id = x.sample_id UNION ALL
  SELECT 'blobs', p.owner_group_id, p.visibility, x.owner_group_id, x.visibility FROM blobs x JOIN samples p ON p.id = x.sample_id
) AS d (child, parent_owner, parent_visibility, owner, visibility)
 WHERE (owner, visibility) IS DISTINCT FROM (parent_owner, parent_visibility) GROUP BY 1, 2, 3 ORDER BY 1, 2, 3;
COMMIT;
```

The ninth derived table, `blob_claims`, exists from 5045 on. On a database at 5045 or later, count it too (below 5045
there is nothing to count, and the table arrives empty):

```sql
SELECT p.visibility AS parent_visibility, x.visibility, count(*) FROM blob_claims x JOIN blobs p ON p.id = x.blob_id
 WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility) GROUP BY 1, 2;
```

The order is run, tick, verify: the tick narrows rows that `verify` would otherwise refuse.

```sh
episcience-migrate run      # 5050: the insert guards lock the parent; the sweep and verify check derived rows
episcience-maint tick       # narrows the derived rows left public under a group parent
episcience-migrate verify   # must exit 0
```

No row changes in the migration and the previous binaries run on it; their own `episcience-migrate verify` refuses
the version. Restart the worker promptly after `run`: with the previous worker binary, two rechecks of one synthesis
at the same time can end in "deadlock detected" (one rolls back and its item stays due). After it, `SELECT * FROM episcience_derived_pair_mismatches()` lists the rows of all
nine derived tables. The tick narrows only: a group row under a public parent, or a row in another group than its
group parent, stays and `verify` names it; decide each one, then set the row's pair to its parent's in a privileged
session (from 5059 on, a file that becomes public also needs the interlock, as 5059 above says). Rollback, on an
explicit decision only: `docs/runbooks/5050-undo.sql`, the step before `5048-undo.sql`; then use a pre-5050
`episcience-migrate`.

## The queue leases (5047)

```sh
# stop episcience-worker first, and check that it is gone
episcience-migrate run      # 5047: claim leases and tokens; the queue definers take them
episcience-migrate verify   # must exit 0
# install and start the 5047+ worker
```

The worker and the migration go together: the queue calls changed, so an earlier worker claims nothing once 5047
is applied, and a 5047+ worker claims nothing before it (each logs a missing function; no job is lost or charged
an attempt). Stop the earlier worker before 5047: a job it is still running can no longer be finished by it, and is
claimed again ten minutes after it started, at once if it started earlier than that, at the cost of one attempt.
The API and MCP servers run unchanged on either side. No row's state changes at migration time. Jobs left
`running` by earlier interruptions are settled by the new worker's first claims: run again when they have
attempts left, ended when they have none, and ended `failed: expired` when older than 24 hours, each with its
synthesis, and one `synthesis.failed` event for each public one ended. A synthesis left `pending` or `running` by a
job that had already ended before 5047 is not repaired. Rollback, on an explicit decision only: stop the worker,
run `docs/runbooks/5047-undo.sql` (the step before `5046-undo.sql`; it sends the jobs left `running` back to the
queue), then install and start the pre-5047 worker.

## The queue defer (5046)

```sh
episcience-migrate run      # 5046: the queue definer episcience_queue_defer
episcience-migrate verify   # must exit 0
```

Run it BEFORE installing the 5046+ worker; no row changes and the previous worker runs unchanged. Until it is
applied, the new worker logs `defer refused` and a job that meets a usage limit uses its attempts. Rollback, on
an explicit decision only: install the pre-5046 binaries, restart the worker, then run
`docs/runbooks/5046-undo.sql`, the step before `5045-undo.sql`.

## The figure links (5045)

```sh
episcience-migrate run      # 5045: the table blob_claims, its guards, and a propagation trigger on blobs
episcience-migrate verify   # must exit 0
```

5045 changes no existing row. It takes short locks on `blobs`, `claims`, `agents` and `groups` (a trigger and
the foreign keys; 5 s lock timeout: on a busy database `run` fails with nothing applied; run it again). Run it
BEFORE installing the 5045+ binaries: `attach_figure`, `list_figures` and `PUT /api/v1/eln/figures/upload` need
the table. The previous binary runs unchanged on the migrated database, but its own `episcience-migrate verify`
refuses it (a version and a table it does not know).

Attaching files without their bytes passing through the conversation is off by default. It needs
`EPISCIENCE_FIGURE_UPLOAD_TOKEN_KEY` on both units (read its row above first: its holder can act as any agent on
the upload route) and `EPISCIENCE_UPLOAD_BASE_URL` on the MCP unit. The proxy
in front of the REST server must also pass `PUT /api/v1/eln/figures/upload` with its `Authorization` header
unchanged (up to 8 KiB) and a body of up to `EPISCIENCE_MAX_UPLOAD_BYTES`. The bearer on that route is the figure
token, issued to an authenticated MCP caller; an access token is refused there. Sending it from a file keeps it
out of process lists and shell history:

```sh
umask 077
printf 'Authorization: Bearer %s\n' "$(cat figure-token)" > header.txt
curl -X PUT -H @header.txt --data-binary @figure.png "https://<eln host>/api/v1/eln/figures/upload"
rm header.txt
```

Rollback, on an explicit decision only: install the pre-5045 binaries and restart the MCP server and the
server, export and delete the rows of `blob_claims` (count them as the migration owner, as for 5043 above),
then run `docs/runbooks/5045-undo.sql`. It is the step before `5043-undo.sql`, which refuses while 5045 is
recorded.

## Why the binary is not run from the cargo target directory

Until 2026-08-02 `episcience.service` had `ExecStart=/home/jeremy/.cargo-target/release/episcience-server`,
running straight out of the shared build cache. That coupled a *disk-cleanup* concern to a *prod-uptime*
concern: `cargo clean`, a `CARGO_TARGET_DIR` change, or pruning build artifacts would have deleted the
live service's ExecStart, breaking EpiScience on its next restart (the running process survives via its
open inode, so the breakage surfaces later and looks unrelated). `/home/jeremy/.cargo-target` is also the
*shared* deploy target for EpiGraph builds, so unrelated work could have clobbered it.

Until the application-login switch both units read `EnvironmentFile=<checkout>/.env` (mode 600,
owned by the service user, written by the token-secret rotation script) with
`WorkingDirectory=<checkout>`. From the switch each unit has its own environment file holding the
application login (above); the unit drop-in resets `EnvironmentFile=` before naming the new file, so
the checkout's `.env` is no longer loaded at all, and the token-secret rotation must write the two new
files instead of the checkout's `.env`.
