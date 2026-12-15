# Read-only node (P2.1)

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

TLS 1.3 with mandatory client certificates, HTTP/1.1, empty GET requests
without query strings. Connections last at most 60 seconds. Both principals
can read only `/v1/hello`, `/v1/health` and `/v1/telemetry`. Readiness covers
the node, not workspace health or job admission. Execution capacity is zero.
A missing measurement is null. Request counters reset on process start.

Telemetry has a sample and a base64 Ed25519 signature over the exact compact
UTF-8 JSON bytes of the sample object (sorted keys, no whitespace). Verify
using the enrolled key, check identity and policy digest, persist a per-node
sequence high-water mark, reject repeats and future timestamps and mark
samples stale at 90 seconds using sampled_at. Do not rely on age_seconds
at receipt. Keep local measurements until comparison and soak gates pass.

## Offline update

Run the installed copy with `node update MANIFEST SIGNATURE BINARY` using the
signed workspace manifest, its detached base64 signature and matching native
release. The updater verifies version, architecture, size and digest, runs a
timed probe on copied state, preserves `swarmhub-herdr-node.previous`, swaps
atomically and rolls back a failed second probe. Probes do not bind or edit
live state. This is staging support only. Infra must supervise the restart,
verify authenticated health and restore the previous executable on failed
startup. Do not roll back the live sequence. There is no remote update route.
