//! A bot's reply is its answer: quoting a provider's quota error never moves the bot to the fallback.
use super::job_delivery::{session, workspace};
use crate::bots::{self, desk, testing};

#[test]
fn a_short_reply_quoting_resource_exhausted_does_not_switch_the_bot() {
    let (tmp, history) = testing::journal(&["Main", "Gem"]);
    let gem = testing::bot(&history, "Gem");
    bots::register(
        &history.db().unwrap(),
        &bots::Registration {
            id: gem.id.clone(),
            template: Some("swarmhub-antigravity".into()),
            model: Some("gemini-3-pro".into()),
            ..Default::default()
        },
        1_000,
    )
    .unwrap()
    .unwrap();
    let w = workspace(tmp.path(), history);
    let agent = session(&w.history, &gem.id, "t7", 42, "idle");
    let key = agent["labels"]["swarmhub.launch"].as_str().unwrap();
    crate::history::publish_reply(
        w.history.file(),
        key,
        "Antigravity CLI",
        "The API answered 429 RESOURCE_EXHAUSTED; I added a retry with backoff.",
        None,
    )
    .unwrap();
    desk::read_replies(&w).unwrap();
    let db = w.history.db().unwrap();
    assert_eq!(bots::quota_fallback::active(&db, &gem.id), None);
    assert!(!bots::quota_fallback::held(&db, &gem.id));
    assert!(bots::quota_fallback::out_of_quota(&db, crate::history::now()).unwrap().is_empty());
}

/// Nothing is typed into an agent that stopped on a quota error while the switch to the fallback is pending:
/// the rows wait for the bot's next agent.
#[tokio::test]
async fn nothing_is_typed_into_an_agent_in_a_quota_error() {
    use super::job_delivery::FakeCore;
    let (tmp, history) = testing::journal(&["Main", "Gem"]);
    let gem = testing::bot(&history, "Gem");
    bots::register(
        &history.db().unwrap(),
        &bots::Registration { id: gem.id.clone(), template: Some("swarmhub-antigravity".into()), ..Default::default() },
        1_000,
    )
    .unwrap()
    .unwrap();
    let w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let mut agent = session(&w.history, &gem.id, "t7", 42, "error");
    agent["template"] = "swarmhub-antigravity".into();
    agent["status"]["msg"] = "Error: RESOURCE_EXHAUSTED: quota exceeded".into();
    core.agents(vec![agent]);
    let row = bots::write(&w.history, |ctx| {
        bots::rules::post(ctx, bots::rules::Post { bot: &gem.id, text: "[From SwarmHub] A job ended.", cause: "outcome", ..Default::default() })
    })
    .unwrap();
    for task in desk::drain(&w) {
        tokio::time::timeout(std::time::Duration::from_secs(10), task).await.unwrap().unwrap();
    }
    assert!(core.writes().is_empty(), "typed into the errored agent: {:?}", core.writes());
    let state: String = w.history.db().unwrap().query_row("SELECT state FROM bot_outbox WHERE id=?1", [row], |r| r.get(0)).unwrap();
    assert_eq!(state, "pending");
}
