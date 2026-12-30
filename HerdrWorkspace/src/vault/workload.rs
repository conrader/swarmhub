//! Workload entries use a separate executor Vault and never belong to a launch.
const FIXTURE_ENTRY: &str = "SWARMHUB_WORKLOAD_FIXTURE";

/// Names a bot can never request, fill or receive. `imap <host> …` (mailbox passwords for email
/// triggers) and `watch <host> …` (tokens for watching a private page) are created only by the
/// person, directly in the Vault, and the bridge only ever sends them to that host, so no agent
/// may name, fill or read one.
pub(crate) fn reserved_name(name: &str) -> bool {
    let prefixed = |prefix: &str| {
        name.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    name.eq_ignore_ascii_case(FIXTURE_ENTRY)
        || prefixed("imap ")
        || prefixed("watch ")
        || prefixed("gcal ")
        || prefixed("gdrive ")
        || prefixed("gdrive_oauth_")
        || prefixed("google_oauth_")
        || prefixed("gmail ")
        || prefixed("google oauth ")
        // Only connected accounts' own entries: a person may have named an entry of theirs "github …".
        || prefixed(crate::github_auth::VAULT_PREFIX)
}

#[cfg(test)]
mod fixture;
#[cfg(test)]
pub(crate) use fixture::*;

#[cfg(test)]
pub(crate) mod outbound;
