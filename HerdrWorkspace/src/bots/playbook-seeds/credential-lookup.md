## Canonical State
- Look up the account in the workspace's authorized credential store and approved account inventory.

## Preflight (run before delegating or reporting a block)
1. Confirm which service and account the task refers to and confirm permission to access that credential.

## Steps
1. Search authorized vault and account inventory metadata for the service and the account identifier.
2. Use the credential through the approved access path. Keep values out of chat, terminal logs and reports.
3. Record the vault reference and a read-only verification result if the task authorizes a live check.

## Known Error Recovery
- If an entry is missing or ambiguous, report which inventory and account you checked. Request the exact vault reference or the account owner's help.
