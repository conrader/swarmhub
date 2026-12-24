use crate::{gcal_oauth, gdrive_oauth, gmail_oauth};

pub(crate) enum Grant {
    Gmail { send: bool, compose: bool },
    Drive { write: bool },
    Calendar { write: bool },
}

impl Grant {
    /// Omitted scope can mean unchanged under RFC 6749 §5.1. Require positive
    /// evidence for send/write. Extra scopes never increase the local grant.
    pub(crate) fn validate(&self, returned: Option<&str>) -> Result<(), &'static str> {
        let (requested, elevated) = match *self {
            Self::Gmail { send, compose } => {
                (gmail_oauth::scope_string_for(send, compose), send || compose)
            }
            Self::Drive { write } => (gdrive_oauth::oauth_scope_string(write).to_owned(), write),
            Self::Calendar { write } => (gcal_oauth::oauth_scope_string(write).to_owned(), write),
        };
        if returned.is_none() && !elevated {
            return Ok(());
        }
        let actual = returned.unwrap_or_default();
        if requested.split_ascii_whitespace().all(|required| {
            actual.split_ascii_whitespace().any(|scope| {
                scope == required
                    || (required == "https://www.googleapis.com/auth/userinfo.email"
                        && scope == "email")
            })
        }) {
            Ok(())
        } else {
            Err(
                "Google did not grant all required permissions. Reconnect and allow the requested access.",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevated_access_requires_explicit_complete_scope_tokens() {
        for (grant, read, full) in [
            (
                Grant::Gmail { send: true, compose: false },
                gmail_oauth::scope_string(false),
                gmail_oauth::scope_string_for(true, false),
            ),
            (
                Grant::Gmail { send: true, compose: true },
                gmail_oauth::scope_string_for(true, false),
                gmail_oauth::scope_string(true),
            ),
            (
                Grant::Drive { write: true },
                gdrive_oauth::oauth_scope_string(false).into(),
                gdrive_oauth::oauth_scope_string(true).into(),
            ),
            (
                Grant::Calendar { write: true },
                gcal_oauth::oauth_scope_string(false).into(),
                gcal_oauth::oauth_scope_string(true).into(),
            ),
        ] {
            assert!(grant.validate(None).is_err());
            assert!(grant.validate(Some("")).is_err());
            assert!(grant.validate(Some(&read)).is_err());
            assert!(grant.validate(Some(&format!("{full}.extra"))).is_err());
            let alias = full.replace("https://www.googleapis.com/auth/userinfo.email", "email");
            assert!(grant.validate(Some(&format!("openid {alias}"))).is_ok());
        }
    }
}
