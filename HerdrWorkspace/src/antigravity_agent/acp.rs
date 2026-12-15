#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::structured::{Event, Protocol};

    #[test]
    fn acp_disposable_contract() {
        let p = Protocol::Acp;
        assert_eq!(
            p.open(2, "/tmp", None),
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}})
        );
        for id in 3..1003 {
            let frame = p.prompt(id, "session", "file\n/tmp/a");
            assert_eq!(frame["params"]["sessionId"], "session");
            assert_eq!(frame["params"]["prompt"][0]["text"], "file\n/tmp/a");
            let update = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}});
            assert_eq!(p.event(&update, "other", id), Event::Ignore);
            assert_eq!(
                p.event(&update, "session", id),
                Event::Started(id.to_string())
            );
            let end = json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}});
            assert_eq!(p.event(&end, "session", id + 1), Event::Ignore);
            assert_eq!(
                p.event(&end, "session", id),
                Event::Completed(id.to_string())
            );
        }
        let denied = p.deny(&json!({"id":7,"method":"session/request_permission"}));
        assert_eq!(denied["result"]["outcome"]["outcome"], "cancelled");
        assert_eq!(
            p.cancel(8, "s", "t"),
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
        );
        assert_eq!(
            p.event(&json!({"jsonrpc":"2.0","id":9,"error":{"code":-1}}), "s", 9),
            Event::Failed
        );
    }
}

use crate::dispatch::structured::{self, Protocol, Wire};
use serde_json::{Value, json};
use std::{io, path::Path, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout},
};

struct StdioWire {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}
impl Wire for StdioWire {
    async fn send(&mut self, frame: Value) -> io::Result<()> {
        self.input.write_all(format!("{frame}\n").as_bytes()).await
    }
    async fn recv(&mut self) -> io::Result<Value> {
        let line = self
            .output
            .next_line()
            .await?
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        Ok(serde_json::from_str(&line)?)
    }
}
pub(super) fn launch(
    cmd: std::process::Command,
    path: &Path,
    key: &str,
) -> Result<(), super::Error> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let mut child=tokio::process::Command::from(cmd).stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn()?;
        let mut wire=StdioWire{input:child.stdin.take().unwrap(),output:BufReader::new(child.stdout.take().unwrap()).lines()};
        let p=Protocol::Acp;
        let hello=structured::request(&mut wire,p,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await?;
        if hello["protocolVersion"]!=1{return Err("Unsupported ACP protocol".into())}
        let cwd=std::env::current_dir()?;
        let result=structured::request(&mut wire,p,p.open(2,cwd.to_str().ok_or("Invalid folder")?,None)).await?;
        let session=result["sessionId"].as_str().ok_or("ACP did not bind a session")?;
        structured::serve(wire,p,path,key,session).await
    })
}

pub(super) fn matches_session(
    db: &rusqlite::Connection,
    key: &str,
    id: &str,
) -> rusqlite::Result<bool> {
    db.query_row("SELECT NOT EXISTS(SELECT 1 FROM structured_launches WHERE launch_key=?1 AND provider_session IS NOT ?2)",
        rusqlite::params![key,id],|row|row.get(0))
}

#[tokio::test]
async fn disposable_stdio_denies_permission_while_waiting_for_new_session() {
    // The fixture only sees a private pipe, never the terminal's stdin.
    let script = r#"
        read -r open
        printf '%s\n' '{"jsonrpc":"2.0","id":9,"method":"session/request_permission","params":{"sessionId":"s"}}'
        read -r answer
        case "$answer" in *cancelled*) ;; *) exit 1 ;; esac
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}'
    "#;
    let mut child = tokio::process::Command::new("/bin/sh")
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut wire = StdioWire {
        input: child.stdin.take().unwrap(),
        output: BufReader::new(child.stdout.take().unwrap()).lines(),
    };
    let p = Protocol::Acp;
    let reply = structured::request(&mut wire, p, p.open(2, "/tmp", None))
        .await
        .unwrap();
    assert_eq!(reply["sessionId"], "s");
    assert!(child.wait().await.unwrap().success());
}
