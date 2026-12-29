## Canonical State
- Browser Box runs under the workspace's designated browser holder. Use the registered Browser Box and its existing profile.

## Preflight (run before delegating or reporting a block)
1. Confirm the requested site, account and Browser Box holder. Check the existing session and authorization before opening the sign-in flow.

## Steps
1. Open the expected site in Browser Box and check whether its existing profile is already signed in.
2. Use the site's normal sign-in flow if needed. Before asking the account owner to approve a phone 2FA, push notification, 3DS, or passkey prompt, call `browser_hand_to_person` (or `browser_watch_page`) with the exact next-step context in `reason`, tell them you will continue automatically once approved on their phone, and end your turn.
3. When woken by a hold-released page-change notice, immediately inspect with `browser_snapshot` and resume the task without waiting for a chat reply. If a wake notice says the hold was not released (for example tab closed or error), inspect read-only or check in with the account owner first.
4. Verify access with a read-only probe and report the observed account and result without credential values.

## Known Error Recovery
- For a 401 or expired session, verify the host and account and check the existing profile before asking for a fresh sign-in.

Paying by card is not part of signing in: check the merchant and the total, then use `browser_fill_vault_card`. Never type, ask for or read card details. Wait for the purchase approval, check the total again, press the pay button once, and use `browser_hand_to_person` for 3DS. Never save the card or retry an unclear payment.
