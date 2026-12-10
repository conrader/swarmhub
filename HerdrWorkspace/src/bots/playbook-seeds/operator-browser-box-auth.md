## Canonical State
- Browser Box runs under the workspace's designated browser holder. Use the registered Browser Box and its existing profile.

## Preflight (run before delegating or reporting a block)
1. Confirm the requested site, account and Browser Box holder. Check the existing session and authorization before opening the sign-in flow.

## Steps
1. Open the expected site in Browser Box and check whether its existing profile is already signed in.
2. Use the site's normal sign-in flow if needed. Let the account owner complete consent, MFA or interactive identity checks.
3. Verify access with a read-only probe and report the observed account and result without credential values.

## Known Error Recovery
- For a 401 or expired session, verify the host and account and check the existing profile before asking for a fresh sign-in.
