# Hosted Google sign-in

The native Gmail, Drive and Calendar connectors default to `https://oauth.swarmhub.org`. The workspace generates a single-use state and PKCE verifier and keeps the verifier in memory until the callback. The broker signs the loopback destination, client state, service and requested scopes for ten minutes. After Google redirects back, the broker sends the browser to the workspace with a two-minute signed ticket in the `code` field. The workspace passes this opaque value back to the broker with its PKCE verifier. The broker requires Google to report an approved scope set within the signed request before releasing tokens. On refresh the broker checks any returned scopes against the same allowlist. Refresh tokens carry no broker-signed service information, and Google may omit unchanged scopes. The broker sees codes, verifiers and tokens in transit. It stores no grants, runs without a database and retains only in-memory rate counters. The workspace saves tokens in Vault and calls Google APIs directly.

## Workspace configuration

- Configure and unlock the workspace Vault. With SSH, forward the workspace port to the same loopback port on the Mac.
- For a different broker, set `SWARMHUB_GOOGLE_OAUTH_BROKER_URL` to the same canonical HTTPS origin on the workspace and the Mac app. The app independently checks the Gmail authorization destination. Omit the variable for the hosted default. An empty value, `off` or `none` disables the broker.
- Choose **… → Use custom Google OAuth…** to save `google oauth client` in Vault. This overrides the broker for all three connectors. Custom clients use Google's endpoints directly and must support the workspace callback shown in settings. Drive and Calendar check environment credential pairs first, then Vault, then credential files, and finally the broker. Existing service-specific Vault aliases still work. Owner-only credential JSON files are supported via `SWARMHUB_GOOGLE_CREDENTIALS_FILE` or the Gmail, GDrive and GCal equivalents. Drive and Calendar also check `SWARMHUB_DRIVE_CREDENTIALS_FILE`.
- Hosted Gmail sign-in supports read-only access. Requesting Gmail send authorization requires custom Google OAuth credentials.
- Reconnect accounts after changing the custom client ID or broker origin. The workspace records the issuing client ID or broker origin in Vault and reuses a refresh token on reconnect only for a matching issuer. Legacy direct grants without a client ID can still refresh directly with Google. The workspace records the client ID after the first successful refresh and never forwards legacy direct grants to the broker.

## Google Cloud release checklist

1. Set up separate test and production projects. Enable Gmail, Drive and Calendar APIs. Configure branding, verified domain ownership for swarmhub.org, support contacts, public homepage, privacy policy and terms. Add test accounts before testing.
2. Create a **Web application** OAuth client. Register exactly `https://oauth.swarmhub.org/v1/google/oauth/callback`. Keep the credentials on the broker host only.
3. Declare the scopes below under `https://www.googleapis.com/auth/`. Each flow includes `userinfo.email`. Gmail requests `gmail.readonly`, or `gmail.readonly` with `gmail.send` and `gmail.compose` (the broker also retains the legacy `gmail.readonly` + `gmail.send` set for backwards compatibility). Drive requests `drive.readonly` or `drive`. Calendar requests `calendar.readonly` and adds `calendar.events` for writes.
4. Document why each scope is necessary, how to revoke access, retention and deletion, broker token handling and the workspace data flow. Provide a demo for each consent and upgrade. Review [Google OAuth policies](https://developers.google.com/identity/protocols/oauth2/policies) and complete [restricted scope verification](https://developers.google.com/identity/protocols/oauth2/production-readiness/restricted-scope-verification), including any required security assessment, before public rollout.
5. Exercise consent, denial, forced refresh, disconnect and reauthorization in a test deployment. Confirm that scope denial never enables write access. Verify Google approval and publishing status before enabling public use.

## OVH deployment runbook

Point the `oauth.swarmhub.org` A record at the ovh host. Add AAAA only if IPv6 reaches the same proxy. Allow public TCP 80 and 443 for Caddy and certificate issuance. Keep port 9417 private.

In `services/google-oauth-broker`, run `cargo test --locked` and `cargo build --release --locked` on a compatible Linux build host. Install the release binary as root-owned executable `/usr/local/bin/google-oauth-broker`. Create a root-owned mode 0600 file `/etc/google-oauth-broker.env` outside the repository. Supply a separate random signing secret generated with `openssl rand -hex 32`. Rotating it invalidates outstanding consent sessions.

```dotenv
PUBLIC_ORIGIN=https://oauth.swarmhub.org
GOOGLE_CLIENT_ID=<web client ID>
GOOGLE_CLIENT_SECRET=<web client secret>
STATE_HMAC_SECRET=<random signing secret>
```

Install `/etc/systemd/system/google-oauth-broker.service`.

```ini
[Unit]
Description=SwarmHub Google OAuth broker
After=network-online.target

[Service]
DynamicUser=yes
EnvironmentFile=/etc/google-oauth-broker.env
ExecStart=/usr/local/bin/google-oauth-broker
Restart=on-failure
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
LimitCORE=0

[Install]
WantedBy=multi-user.target
```

Use a dedicated Caddy site. Overwrite the client IP header on every request. The broker allows 60 token requests per minute per IP, limits JSON requests to 16 KiB and binds to loopback. Keep the host single-tenant. Do not enable access logs, debug logging, query capture, header tracing or body capture on this site or any upstream proxy. Exclude the site from shared access logs and redact request URIs and Location headers from proxy error reporting.

```caddyfile
oauth.swarmhub.org {
    log {
        output discard
    }
    reverse_proxy 127.0.0.1:9417 {
        header_up X-Real-IP {remote_host}
    }
}
```

During the approved rollout, validate the Caddyfile with `caddy validate --config /etc/caddy/Caddyfile`, run `systemctl daemon-reload` and `systemctl enable --now google-oauth-broker`, then reload Caddy. Check both `http://127.0.0.1:9417/healthz` on ovh and `https://oauth.swarmhub.org/healthz` externally for HTTP 200 and `{"ok":true}`. Monitor health and aggregate status counts only. To roll back, restore the previous binary and matching environment or disable the broker on workspaces and use custom OAuth.
