//! Konrad's own Chrome as the holder bot's browser: the per-bot mode, the pairing store, the extension's
//! connection (`Link`), and the CDP shim with its endpoint on `cdp.sock`.

#[cfg(test)]
mod e2e_tests;
pub(crate) mod endpoint;
#[cfg(test)]
mod endpoint_tests;
pub(crate) mod pairing;
#[cfg(test)]
mod pairing_tests;
pub(crate) mod routes;
#[cfg(test)]
mod routes_tests;
pub(crate) mod shim;
#[cfg(test)]
mod shim_tests;
mod socket;

use ring::{
    constant_time::verify_slices_are_equal,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot};

/// The SwarmHub extension's id, pinned by the `key` in its manifest (`Resources/ChromeExtension/manifest.json`):
/// the first 32 hex digits of the SHA-256 of the key's DER, each mapped `0-f` to `a-p`. Only its Origin may
/// open the socket.
pub(crate) const EXTENSION_ID: &str = "mclnbopiedbapodpihmomlpoodkmlgnc";
/// The extension's WebSocket; the one route `main::local_browser` lets through without the workspace token.
pub(crate) const SOCKET_PATH: &str = "/api/browser-chrome/socket";
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How many extension sockets may be open at once before they authenticate.
const HANDSHAKES: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Box,
    Chrome,
}

/// The mode of a bot, looked up by id; Err (`MODE_UNREADABLE`) when the store cannot be read.
pub(crate) type ModeOf = Arc<dyn Fn(&str) -> Result<Mode, String> + Send + Sync>;

pub(crate) fn holder_changed(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO bot_state (key,value) VALUES ('browser_chrome_holder_revision','1')
         ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1",
        [],
    )?;
    Ok(())
}

pub(crate) const NOT_CONNECTED: &str = "The person's Chrome isn't connected (open Chrome on the Mac).";
pub(crate) const DISCONNECTED: &str = "The person's Chrome disconnected during this call; try again.";
pub(crate) const NO_UPLOAD: &str = "browser_file_upload is not available in the person's Chrome yet.";
pub(crate) const CHROME_PAUSED: &str =
    "The person paused you in their Chrome. Wait, or ask them to switch Pause off.";
pub(crate) const CHROME_RESUME_NOTICE: &str =
    "[From SwarmHub] The person resumed Chrome on this Mac (Pause off). You can continue your browser actions now.";
/// A tool call while the bot's mode cannot be read: refused, never sent to the box instead.
pub(crate) const MODE_UNREADABLE: &str =
    "The server could not read which browser this bot uses right now. Try again.";
pub(crate) const UNPAUSE_ASKED: &str =
    "The person was asked in the SwarmHub app to switch Pause off in Chrome. Wait for them.";
pub(crate) const CODE_INVALID: &str =
    "This pairing code is not valid any more. Ask for a new one in the SwarmHub app.";

fn key(bot: &str) -> String {
    format!("browser_mode:{bot}")
}

/// The bot's browser mode; missing or any other value reads as the box.
pub(crate) fn mode(db: &Connection, bot: &str) -> rusqlite::Result<Mode> {
    let value: Option<String> = db
        .query_row(
            "SELECT value FROM bot_state WHERE key=?1",
            [key(bot)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(if value.as_deref() == Some("chrome") {
        Mode::Chrome
    } else {
        Mode::Box
    })
}

pub(crate) fn set_mode(db: &Connection, bot: &str, mode: Mode) -> rusqlite::Result<()> {
    let value = match mode {
        Mode::Box => "box",
        Mode::Chrome => "chrome",
    };
    db.execute(
        "INSERT INTO bot_state (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key(bot), value],
    )?;
    Ok(())
}

/// The Chrome tab group the bot works in.
pub(crate) fn group_title(bot_name: &str) -> String {
    format!("SwarmHub · {bot_name}")
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct LinkStatus {
    pub connected: bool,
    pub paused: bool,
    pub paused_since_ms: Option<i64>,
    pub attached: usize,
}

/// A pairing that waits for the person's Allow or Deny in the app.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PairingRequest {
    pub id: String,
    pub mac: String,
    pub bot: String,
}

/// The one authenticated extension socket: what to send it, and the calls it has not answered yet.
/// Dropping it cancels the socket independently of the outbound queue and fails those calls.
struct Conn {
    generation: u64,
    out: mpsc::UnboundedSender<String>,
    _closed: oneshot::Sender<()>,
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
}

#[derive(Default)]
struct State {
    conn: Option<Conn>,
    generations: u64,
    next_id: u64,
    paused: bool,
    paused_since_ms: Option<i64>,
    attached: usize,
    unpause_note: Option<String>,
    request: Option<(PairingRequest, oneshot::Sender<bool>)>,
    /// Chrome's user agent, from the connected extension's first message.
    user_agent: Option<String>,
}

/// The extension's connection, one per server (`Boxes.chrome`). The state sits behind a plain mutex that is
/// never held across an await.
pub(crate) struct Link {
    state: Mutex<State>,
    events: broadcast::Sender<Value>,
    codes: pairing::Codes,
    /// One permit per socket that has not authenticated yet (`socket::upgrade`).
    pub(super) handshakes: Arc<Semaphore>,
    /// Who may use the CDP endpoint on `cdp.sock` (`endpoint::mint`).
    pub(super) cdp: endpoint::Access,
}

impl Default for Link {
    fn default() -> Self {
        Link {
            state: Mutex::default(),
            events: broadcast::channel(4096).0,
            codes: pairing::Codes::default(),
            handshakes: Arc::new(Semaphore::new(HANDSHAKES)),
            cdp: endpoint::Access::default(),
        }
    }
}

impl Link {
    pub(crate) fn status(&self) -> LinkStatus {
        let state = self.state.lock().unwrap();
        LinkStatus {
            connected: state.conn.is_some(),
            paused: state.paused,
            paused_since_ms: state.paused_since_ms,
            attached: state.attached,
        }
    }

    /// Calls the extension: its result, its error text, `NOT_CONNECTED` without a socket, and `DISCONNECTED`
    /// when the socket drops or Chrome does not answer within 30 s (a sleeping Mac keeps the socket silent).
    pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let (answer, answered) = oneshot::channel();
        let (generation, id) = {
            let mut state = self.state.lock().unwrap();
            state.next_id += 1;
            let id = state.next_id;
            let Some(conn) = state.conn.as_mut() else {
                return Err(NOT_CONNECTED.into());
            };
            if conn
                .out
                .send(json!({"id":id,"method":method,"params":params}).to_string())
                .is_err()
            {
                return Err(NOT_CONNECTED.into());
            }
            conn.pending.insert(id, answer);
            (conn.generation, id)
        };
        match tokio::time::timeout(CALL_TIMEOUT, answered).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(DISCONNECTED.into()),
            Err(_) => {
                if let Some(conn) = self
                    .state
                    .lock()
                    .unwrap()
                    .conn
                    .as_mut()
                    .filter(|c| c.generation == generation)
                {
                    conn.pending.remove(&id);
                }
                Err(DISCONNECTED.into())
            }
        }
    }

    /// The connected Chrome's user agent, when its extension said it.
    pub(crate) fn user_agent(&self) -> Option<String> {
        self.state.lock().unwrap().user_agent.clone()
    }

    /// The extension's events, and `{"event":"gone"}` each time its socket drops.
    pub(crate) fn events(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    /// Asks the person to switch Pause off in Chrome; the note stays in the status until Pause is off.
    pub(crate) fn ask_unpause(&self, bot_name: &str) {
        let mut state = self.state.lock().unwrap();
        state.unpause_note = Some(format!(
            "{bot_name} asks you to switch Pause off in Chrome."
        ));
        if let Some(conn) = &state.conn {
            let _ = conn
                .out
                .send(json!({"method":"askUnpause","params":{"bot":bot_name}}).to_string());
        }
    }

    pub(crate) fn unpause_asked(&self) -> Option<String> {
        self.state.lock().unwrap().unpause_note.clone()
    }

    /// Closes the current socket (after an unpair, or before a new pairing takes over).
    pub(crate) fn kick(&self) {
        let mut state = self.state.lock().unwrap();
        self.drop_conn(&mut state);
    }

    /// Waits for the person: the 16-hex id the app answers under, and the answer. A newer request denies the older.
    pub(crate) fn request_pairing(
        &self,
        mac: &str,
        bot: &str,
    ) -> (String, oneshot::Receiver<bool>) {
        let mut raw = [0u8; 8];
        SystemRandom::new()
            .fill(&mut raw)
            .expect("system randomness");
        let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let (answer, answered) = oneshot::channel();
        let request = PairingRequest {
            id: id.clone(),
            mac: mac.to_owned(),
            bot: bot.to_owned(),
        };
        if let Some((_, older)) = self
            .state
            .lock()
            .unwrap()
            .request
            .replace((request, answer))
        {
            let _ = older.send(false);
        }
        (id, answered)
    }

    /// The person's Allow or Deny; false when nothing waits under this id.
    pub(crate) fn answer_pairing(&self, id: &str, allow: bool) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.request.as_ref().is_none_or(|(request, _)| {
            verify_slices_are_equal(request.id.as_bytes(), id.as_bytes()).is_err()
        }) {
            return false;
        }
        let (_, answer) = state.request.take().expect("checked above");
        let _ = answer.send(allow);
        true
    }

    /// Discards an invitation and denies its outstanding request when its scope changes.
    pub(crate) fn invalidate_pairing(&self) {
        self.codes.invalidate();
        self.deny_pairing();
    }

    pub(crate) fn deny_pairing(&self) {
        if let Some((_, answer)) = self.state.lock().unwrap().request.take() {
            let _ = answer.send(false);
        }
    }

    pub(crate) fn pairing_request(&self) -> Option<PairingRequest> {
        self.state
            .lock()
            .unwrap()
            .request
            .as_ref()
            .map(|(request, _)| request.clone())
    }

    /// Drops a request whose socket went away or whose code expired.
    pub(super) fn cancel_pairing(&self, id: &str) {
        let mut state = self.state.lock().unwrap();
        if state
            .request
            .as_ref()
            .is_some_and(|(request, _)| request.id == id)
        {
            state.request = None;
        }
    }

    /// An authenticated socket starts: it replaces (closes) the older one. Returns its generation and what to
    /// send it. Also a test's fake extension.
    pub(super) fn connect(
        &self,
        user_agent: Option<String>,
    ) -> (u64, mpsc::UnboundedReceiver<String>, oneshot::Receiver<()>) {
        let (out, receiver) = mpsc::unbounded_channel();
        let (closed, canceled) = oneshot::channel();
        let mut state = self.state.lock().unwrap();
        self.drop_conn(&mut state);
        state.generations += 1;
        let generation = state.generations;
        state.conn = Some(Conn {
            generation,
            out,
            _closed: closed,
            pending: HashMap::new(),
        });
        state.user_agent = user_agent;
        (generation, receiver, canceled)
    }

    /// A message from the socket of this generation: an answer to a call, or an event.
    /// Returns `true` when Chrome transitioned from `paused = true` to `paused = false`.
    pub(super) fn receive(&self, generation: u64, message: Value) -> bool {
        let mut state = self.state.lock().unwrap();
        let Some(conn) = state.conn.as_mut().filter(|c| c.generation == generation) else {
            return false;
        };
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            if let Some(answer) = conn.pending.remove(&id) {
                let result = match message.get("error") {
                    Some(error) => Err(error
                        .as_str()
                        .map_or_else(|| error.to_string(), str::to_owned)),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = answer.send(result);
            }
            return false;
        }
        let mut resumed = false;
        match message.get("event").and_then(Value::as_str) {
            Some("ping") | None => return false,
            Some("state") => {
                let paused = message
                    .get("paused")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if paused && !state.paused {
                    state.paused_since_ms = Some(crate::history::now());
                } else if !paused {
                    resumed = state.paused;
                    state.paused_since_ms = None;
                    state.unpause_note = None;
                }
                state.paused = paused;
                state.attached =
                    message.get("attached").and_then(Value::as_u64).unwrap_or(0) as usize;
            }
            Some(_) => {}
        }
        let _ = self.events.send(message);
        resumed
    }

    /// The socket of this generation closed.
    pub(super) fn ended(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if state
            .conn
            .as_ref()
            .is_some_and(|c| c.generation == generation)
        {
            self.drop_conn(&mut state);
        }
    }

    fn drop_conn(&self, state: &mut State) {
        if state.conn.take().is_some() {
            state.paused = false;
            state.paused_since_ms = None;
            state.attached = 0;
            state.user_agent = None;
            let _ = self.events.send(json!({"event":"gone"}));
        }
    }
}
