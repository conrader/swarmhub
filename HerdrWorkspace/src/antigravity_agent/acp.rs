#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::structured::{Event, Protocol};

    #[test]
    fn acp_disposable_contract() {
        let p = Protocol::Acp;
        assert_eq!(p.open(2, "/tmp", None), json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}));
        for id in 3..1003 {
            let frame = p.prompt(id,"session","file\n/tmp/a");
            assert_eq!(frame["params"]["sessionId"],"session");
            assert_eq!(frame["params"]["prompt"][0]["text"],"file\n/tmp/a");
            let update = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}});
            assert_eq!(p.event(&update,"other",id),Event::Ignore);
            assert_eq!(p.event(&update,"session",id),Event::Started(id.to_string()));
            let end = json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}});
            assert_eq!(p.event(&end,"session",id+1),Event::Ignore);
            assert_eq!(p.event(&end,"session",id),Event::Completed(id.to_string()));
        }
        let denied=p.deny(&json!({"id":7,"method":"session/request_permission"}));
        assert_eq!(denied["result"]["outcome"]["outcome"],"cancelled");
        assert_eq!(p.cancel(8,"s","t"),json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}));
        assert_eq!(p.event(&json!({"jsonrpc":"2.0","id":9,"error":{"code":-1}}),"s",9),Event::Failed);
    }
}
