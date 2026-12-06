//! Post-verification contract for the Comms-owned dispatcher.
use super::{Email, gmail};
use serde::{Deserialize, Serialize};

pub(crate) trait Adapter: Send + Sync {
    /// Resolve against Comms enrollment. None means unavailable or ambiguous.
    /// An explicit alias must be returned verbatim, even if its mailbox owner differs.
    fn verified_sender(&self, requested: Option<&str>) -> Option<String>;
    fn dispatch(&self, request: &Dispatch<'_>) -> Result<Receipt, ()>;
}

#[derive(Serialize)]
pub(crate) struct Dispatch<'a> {
    pub dispatch_id: &'a str,
    pub payload: Payload<'a>,
}

#[derive(Serialize)]
pub(crate) struct Payload<'a> {
    #[serde(rename = "from")]
    from: &'a str,
    to: String,
    subject: &'a str,
    body: &'a str,
}

impl<'a> Dispatch<'a> {
    pub(super) fn new(dispatch_id: &'a str, email: &'a Email) -> Option<Self> {
        if email.to.is_empty() || email.subject.trim().is_empty()
            || !email.cc.is_empty() || !email.bcc.is_empty()
            || email.in_reply_to.is_some() || email.thread_id.is_some()
        {
            return None;
        }
        Some(Self { dispatch_id, payload: Payload {
            from: &email.sender, to: email.to.join(", "), subject: &email.subject, body: &email.body,
        } })
    }

    pub(super) fn outcome(&self, reply: Result<Receipt, ()>) -> gmail::Submission {
        match reply {
            Ok(Receipt { dispatch_id, status: Status::Sent, message_id: Some(id) })
                if dispatch_id == self.dispatch_id && id != "None" && !id.trim().is_empty()
                    && id.chars().all(|c| !crate::email_drafts::control(c)) =>
                    gmail::Submission::Accepted(id),
            Ok(Receipt { dispatch_id, status: Status::Rejected, message_id: None })
                if dispatch_id == self.dispatch_id => gmail::Submission::NotSubmitted,
            _ => gmail::Submission::Reconciliation,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    dispatch_id: String,
    status: Status,
    // Required field, including for non-sent receipts.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    message_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Uncertain,
    Rejected,
    Sent,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn comms_accepts_only_matching_receipts_with_a_provider_id() {
        let email = Email {
            sender: "alias@example.test".into(),
            to: vec!["to@example.test".into()],
            cc: vec![], bcc: vec![],
            subject: "subject".into(), in_reply_to: None, thread_id: None, body: "body".into(),
        };
        let request = Dispatch::new("card", &email).unwrap();
        for reply in [
            json!({"dispatch_id":"other","status":"sent","message_id":"abc123"}),
            json!({"dispatch_id":"card","status":"sent","message_id":null}),
            json!({"dispatch_id":"card","status":"sent","message_id":"invalid\nID"}),
            json!({"dispatch_id":"card","status":"pending","message_id":null}),
            json!({"dispatch_id":"card","status":"uncertain","message_id":null}),
            json!({"dispatch_id":"card","status":"rejected","message_id":"abc123"}),
            json!({"dispatch_id":"card","status":"rejected"}),
        ] {
            let receipt = serde_json::from_value(reply).map_err(|_| ());
            assert!(matches!(request.outcome(receipt), gmail::Submission::Reconciliation));
        }
        let receipt = serde_json::from_value(json!({"dispatch_id":"card","status":"sent","message_id":"gmail:abc123"}))
            .map_err(|_| ());
        assert!(matches!(request.outcome(receipt), gmail::Submission::Accepted(id) if id == "gmail:abc123"));
    }
}
