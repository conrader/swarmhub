# Herdr node (P2.1 and P2.2)

This is the same signed release artifact as the workspace for each architecture.
Infra should install an independent regular copy at
`~/.local/bin/swarmhub-herdr-node` under a dedicated account. The supervised
command is `~/.local/bin/swarmhub-herdr-node node run`. Keep the workspace
binary, workspace state, OpenSSH and rsync untouched. No service is installed
or restarted by these commands.

## Offline enrollment

1. Restrict tailnet grants to the coordinator and any approved read-only RSI
   principal on TCP 9443. Verify stable node IDs out of band. The service
   needs local Tailscale status and whois access via `/usr/bin/tailscale` on
   Linux. On macOS it uses the first executable file in this order
   `/Applications/Tailscale.app/Contents/MacOS/Tailscale`,
   `/usr/local/bin/tailscale`. The resolved executable and its immediate parent
   directory must be root-owned and neither group- nor world-writable.
   It never searches `PATH`.
2. Run `swarmhub-herdr-node node init` as that account. Pin the printed
   base64 Ed25519 public key in the collector. Keep
   `~/.local/state/swarmhub-herdr-node` private (0700). Preserve the signing
   key and sequence across upgrades.
3. Issue distinct server, coordinator and optional RSI certificates from
   a dedicated CA. Use the actual Tailscale IP as the server IP SAN, server
   authentication for the node and client authentication for callers.
   Place `ca.pem`, `server.pem` (leaf first), `server.key` (unencrypted PEM)
   and `policy.json` in the state directory, owned by the account, mode 0600.
   Use `swarmhub-herdr-node node pin CERT.pem` for lowercase leaf DER SHA-256.
   Clients must verify the server CA, IP and pin. Never share client keys
   with the node or reuse SSH keys or workspace credentials.
4. Replace the placeholders below. Times are Unix seconds. Omit RSI when
   unused. For rotation a peer may additionally have
   `"previous":{"sha256":"old-pin","until":1234567890}` with at most 24 hours
   remaining. Changes to any enrollment file invalidate existing connections
   on their next request. Restart under supervision to load new files.
5. Run `swarmhub-herdr-node node check` to validate identity, TLS, local
   ownership and signed sample creation. This consumes one sequence.
   Only `node run` binds. Production rejects loopback, LAN and wildcard IPs.

```json
{
  "bind": "100.64.0.10",
  "node_id": "replace-with-local-stable-id",
  "expires_at": 0,
  "server_sha256": "replace-with-server-pin",
  "coordinator": {"node_id": "replace-with-coordinator-id", "sha256": "replace-with-client-pin"},
  "rsi": {"node_id": "replace-with-rsi-id", "sha256": "replace-with-rsi-pin"}
}
```

On the coordinator host, the coordinator or RSI may use the daemon's stable
node ID. Give each role a separate key pair, certificate and pin. Connect to
the bound Tailscale IP with mutual TLS. For a caller from that same IP,
the daemon checks the IP and stable ID against live Tailscale status.
Remote callers also require a matching Tailscale whois result.

## Protocol

TLS 1.3 with mandatory client certificates and HTTP/1.1. Connections last
at most 60 seconds. Both principals can send empty GETs without queries to `/v1/hello`, `/v1/health` and `/v1/telemetry`. Readiness covers
the node, not workspace health or job admission. RSI has no other access.
The schema-1 telemetry capacity field remains zero. Use leases for admission.
A missing measurement is null. Request counters reset on process start.

Telemetry has a sample and a base64 Ed25519 signature over the exact compact
UTF-8 JSON bytes of the sample object (sorted keys, no whitespace). Verify
using the enrolled key, check identity and policy digest, persist a per-node
sequence high-water mark, reject repeats and future timestamps and mark
samples stale at 90 seconds using sampled_at. Do not rely on age_seconds
at receipt. Keep local measurements until comparison and soak gates pass.

## Coordinator operations (P2.2)

Hello advertises `projects_v1`, `jobs_v1` and `leases_v1`. Existing policies
grant no projects or slots. Add these optional top-level fields to enroll
an isolated project and one slot on a suitable host.

```json
{
  "projects": {"42": {"root": "/srv/build/shop", "lease_class": "heavy_build"}},
  "lease_limits": {"heavy_build": 1}
}
```

All POSTs take up to 1 MiB of UTF-8 JSON. For example, to check project 42,
POST to `/v1/projects/42/check` with a fresh ID, future Unix deadline and
the current hello policy digest. Hash the compact, sorted-key JSON payload
with SHA-256 (lowercase hex). The pinned coordinator asserts workspace,
principal and project ID. It must enforce agent grants and command review.

```json
{
  "request_id": "unique-id", "workspace": "team", "principal": "agent",
  "project_id": "42", "policy_sha256": "from-hello", "deadline": 0,
  "body_sha256": "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
  "payload": {}
}
```

Retry mutations with the same ID, route, owner, revision and payload for
the stored receipt. Changed bindings return 409. Use fresh IDs for renewals.

- Under `/v1/projects/{id}/`, `check` verifies the canonical pinned directory.
  `read` takes relative `path`, optional one-based `offset` and `limit`
  (2,000 lines, 100 KiB per response, 8 MiB input). It returns text, first,
  last, lines and whole-file sha256. `write` takes path and text. `edit`
  takes path and 1–32 ordered `edits` pairs of old and new strings, each
  matching exactly once. Both accept `expected_sha256` and atomically
  replace up to 128 KiB of UTF-8 text, returning bytes and sha256.
  Both return 409 while a job occupies the project. If receipt storage
  fails after replacement, retry with the same binding. A pending request
  succeeds only if the file matches the planned digest. On
  `mutation_uncertain`, inspect the file before submitting a new request.
- POST `/v1/leases/acquire` with `{"class":"heavy_build","slots":1}`.
  Keep the returned lease_id and fencing_epoch. Send both fields to
  `/v1/leases/renew` every 20 seconds and `/v1/leases/release` after use.
  TTL is 60 seconds. Full, stale or occupied requests return 409. An
  expired lease stays charged while a supervisor holds it. Renewal and
  job admission return 409 while the class exceeds its current slot limit.
  A confirmed launch failure before execution marks the job `failed` and
  invalidates its lease. Acquire a new lease for the next job.
- POST `/v1/jobs` or `/v1/projects/{id}/run` with
  `{"argv":["make","test"],"lease":{"lease_id":"…","fencing_epoch":1}}`.
  Each job requires a matching lease (default class heavy_build).
  A second job on the same project returns 409 `project_busy` even with a
  separate lease. An unknown job blocks admission while it holds a lease.
  Optional `seconds` defaults to 120, capped at 600 and the deadline.
  To enable a specific `shell` string in place of argv, pin its exact
  UTF-8 SHA-256 as `reviewed_shell_sha256` on the project. Arbitrary argv
  still allows arbitrary code inside the sandbox.
- Use the returned job_id for GET `/v1/jobs/{id}`, `/result` (terminal
  only) and `/events`. Include the submitting owner's `X-Workspace`,
  `X-Principal` and `X-Project-Id` headers on every job GET. Missing jobs
  and owner mismatches return 404. Events return up to 128 records after the exclusive
  global seq in Last-Event-ID or `?after_seq=N`. Each includes stream,
  byte offset, Unix timestamp, base64 data and chunk sha256. The first
  256 KiB combined are retained with first_seq, last_seq and truncated.
  Terminal stream digests cover all bytes. POST `/cancel` with an empty
  payload and the same owner. The supervisor checks process identity,
  sends TERM, allows up to five seconds, kills survivors and verifies exit.

After removing a project, its owner can still read and cancel existing jobs
and release leases through the coordinator. Use the current policy digest
on cleanup POSTs. New jobs and project operations return 404.

Canonical project roots must be distinct and cannot contain one another.
Use dedicated, single-writer roots with no nested mounts, external hard
links, credentials or service sockets. The daemon walks descriptors without
following symlinks, rejects special files and cross-device paths, and
refuses hard-linked mutation targets. Run under a dedicated non-root Linux
account with working user namespaces and `/usr/bin/bwrap`. Only the project
is mounted writable from the host. System tools and libraries are read-only.
The workload gets private PID and network namespaces and a clean environment.
Execution fails closed on unsupported hosts, including macOS. Configure
service supervision to preserve detached supervisors across daemon restarts.
Protect the private `jobs/ledger.sqlite3` and its sidecars under node state.
They contain output, receipts and the persistent fencing counter. Never
reset or roll them back. Prior-boot unfinished jobs become `unknown` and
are never relaunched. Inspect uncertain same-boot cleanup before restoring
capacity.

## Offline update

Run the installed copy with `node update MANIFEST SIGNATURE BINARY` using the
signed workspace manifest, its detached base64 signature and matching native
release. The updater verifies version, architecture, size and digest, runs a
timed probe on copied state, preserves `swarmhub-herdr-node.previous`, swaps
atomically and rolls back a failed second probe. Probes do not bind or edit
live state. This is staging support only. Infra must supervise the restart,
verify authenticated health and restore the previous executable on failed
startup. Do not roll back the live sequence. There is no remote update route.

## Coordinator project routing

The workspace reads an optional `enrolled-nodes.json` array beside
`workspace.sqlite3`. Install it with `ca.pem`, `client.pem` (leaf first)
and `client.key` (unencrypted PEM) in that private directory. Use mode 0600,
owned by the workspace account, with no links. Keep the CA signing key
offline. Use the same dedicated CA for these enrollments.

```json
[
  {
    "host": "builder",
    "ip": "100.64.0.10",
    "node_id": "replace-with-stable-id",
    "server_sha256": "replace-with-lowercase-leaf-der-sha256",
    "capabilities": ["projects_v1", "jobs_v1", "leases_v1"]
  }
]
```

Use a unique lowercase machine alias, stable ID and Tailscale IP for each
node. The workspace connects directly to that IP on port 9443. Listing
machines shows declared capabilities and unknown reachability. Each project
operation verifies the live hello, identity, protocol, readiness and required
capabilities. Workspace and principal identifiers are SHA-256 digests of
the registered Core identity and agent launch key. The launch key stays on
the coordinator.

Migration 155 adds `project_transports`. Operator tooling should use
`Binding::save` with the immutable project ID and original creation time.
The `project` column stores the decimal registry ID. Missing rows use Core.
For `node`, set `node_host` to the alias and `node_project_id` to the
daemon's policy key. Use letters, digits, dot, underscore and dash for the
key. The default `lease_class` is `heavy_build`. For `local`, use a
Workspace host project with a canonical directory separate from workspace
state. Leave node fields and lease class NULL for local and Core.
Keep roots dedicated and disjoint. Quiesce work and reconcile outstanding
jobs and writes before changing bindings or removing enrollment.

Use `swarmhub-herdr project check NAME` from a granted agent session to
check the selected root. Local runs use direct argv under the same Linux
bubblewrap mounts as daemon runs. Other platforms refuse local runs.
A single word on local is an executable name. A single argument on node
is a shell line and needs the exact reviewed digest in the node policy.
Socket disconnects cancel active node runs. File-spooled requests have no
persistent caller socket and remain subject to the run deadline.
After an ambiguous error, inspect the node and request receipt before
issuing another mutation. The coordinator never retries a submission or
switches transports on failure.
