//! Workload entries use a separate executor Vault and never belong to a launch.
const FIXTURE_ENTRY: &str = "SWARMHUB_WORKLOAD_FIXTURE";

/// Names a bot can never request, fill or receive. `imap <host> …` entries hold mailbox
/// passwords for email triggers: only the person creates them (directly in the Vault), and the
/// bridge only ever sends them to that host, so no agent may name, fill or read one.
pub(crate) fn reserved_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(FIXTURE_ENTRY)
        || name
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("imap "))
}

#[cfg(test)]
mod fixture;
#[cfg(test)]
pub(crate) use fixture::*;

#[cfg(test)]
pub(crate) mod outbound;
