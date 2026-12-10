## Canonical State
- Internal dogfood account: `runstage_prod` → `usr_runstage_dogfood`.
- Canonical runner: `research/ensemble-scene-01-review/run-scene-01-director.mjs`.

## Preflight (run before delegating or reporting a block)
1. Confirm the dogfood account has at least $0.25 available and the effective policy permits the quoted charge. The runner's hard cap is $0.50.
2. Verify local input paths and hashes and inspect the runner's available flags.

## Steps
1. Quote via `https://runstage.dev/api/v2/quote` and run via the canonical runner with a scoped ephemeral test key if authorized; revoke it afterward.
2. Verify the resulting MP4 codec, duration, audio correlation and camera drift.
3. Publish the web MP4 with `swarmhub-herdr publish-file` when authorized and copy the full MP4 to Downloads if requested.

## Known Error Recovery
- A 401 on the Director UI is a signal to check the dogfood API runner and credentials. Use the UI sign-in path when the person explicitly requires UI testing.
- If the person's account has a zero balance, confirm the runner uses the dogfood account before retrying.
