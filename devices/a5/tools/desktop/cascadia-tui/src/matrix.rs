// A Matrix client, as much as the Chat page needs: a password login, the
// joined rooms and their messages from /sync (long-polled on a thread of
// its own), older messages from /messages.  The client-server API over
// HTTPS (ureq, rustls with its own roots), JSON as serde_json's Value.
// Encrypted rooms' messages are shown as such: no end-to-end encryption.
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Duration;

/// A login: the homeserver's base URL, who, the access token.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub base: String,
    pub user_id: String,
    pub token: String,
}

impl Session {
    pub fn parse(s: &str) -> Option<Session> {
        let get = |k: &str| s.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).map(str::to_string);
        Some(Session { base: get("base")?, user_id: get("user_id")?, token: get("token")? })
    }

    pub fn text(&self) -> String {
        format!("base={}\nuser_id={}\ntoken={}\n", self.base, self.user_id, self.token)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Msg {
    pub ts: u64, // ms since the epoch
    pub sender: String,
    pub body: String,
}

pub enum MxEvent {
    Status(String),
    LoggedIn(Session),
    /// the token no longer works
    LoggedOut,
    /// a room's news: its name if it came, the messages, where older ones
    /// start; `reset`: a gap before them, the room's older messages dropped
    Timeline { room: String, name: Option<String>, msgs: Vec<Msg>, prev: Option<String>, reset: bool },
    Older { room: String, msgs: Vec<Msg>, prev: Option<String> },
}

/// A path segment or query value, percent-encoded (room IDs hold ! and :).
pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn agent(secs: u64) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(secs))).http_status_as_error(false).build().into()
}

/// The response's JSON, or the server's errcode and message.
fn json(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value, String> {
    let mut r = r.map_err(|e| e.to_string())?;
    let status = r.status();
    let v: Value = r.body_mut().with_config().limit(64 << 20).read_json().unwrap_or(Value::Null);
    if !status.is_success() {
        let code = v["errcode"].as_str().map(str::to_string).unwrap_or_else(|| status.to_string());
        return Err(format!("{code} {}", v["error"].as_str().unwrap_or("")).trim().to_string());
    }
    Ok(v)
}

/// What was typed as the server, as a base URL: https:// unless it says,
/// then .well-known's homeserver if the server has one.
pub fn base_url(server: &str) -> String {
    let s = server.trim().trim_end_matches('/');
    let url = if s.contains("://") { s.to_string() } else { format!("https://{s}") };
    let wk = json(agent(10).get(format!("{url}/.well-known/matrix/client")).call());
    wk.ok()
        .and_then(|v| v["m.homeserver"]["base_url"].as_str().map(|b| b.trim_end_matches('/').to_string()))
        .unwrap_or(url)
}

/// A password login: the session, or why not.
pub fn login(server: &str, user: &str, password: &str) -> Result<Session, String> {
    let base = base_url(server);
    let body = json!({
        "type": "m.login.password",
        "identifier": { "type": "m.id.user", "user": user.trim() },
        "password": password,
        "initial_device_display_name": "Cascadia TUI",
    });
    let v = json(agent(30).post(format!("{base}/_matrix/client/v3/login")).send_json(&body))?;
    match (v["access_token"].as_str(), v["user_id"].as_str()) {
        (Some(t), Some(u)) => Ok(Session { base, user_id: u.into(), token: t.into() }),
        _ => Err("the server's answer had no access token".into()),
    }
}

/// The token given up (best effort, on a thread).
pub fn logout(s: Session) {
    std::thread::spawn(move || {
        let _ = agent(10).post(format!("{}/_matrix/client/v3/logout", s.base)).header("Authorization", format!("Bearer {}", s.token)).send_empty();
    });
}

/// A timeline event as a line: messages, and encrypted ones as such.
pub fn msg(ev: &Value) -> Option<Msg> {
    let c = &ev["content"];
    let body = match ev["type"].as_str()? {
        "m.room.message" => {
            let b = c["body"].as_str()?; // (redacted: no body, left out)
            match c["msgtype"].as_str().unwrap_or("m.text") {
                "m.emote" => format!("* {b}"),
                "m.image" => format!("[image] {b}"),
                "m.file" => format!("[file] {b}"),
                "m.video" => format!("[video] {b}"),
                "m.audio" => format!("[audio] {b}"),
                _ => b.to_string(),
            }
        }
        "m.room.encrypted" => "🔒 (encrypted: not readable here)".into(),
        _ => return None,
    };
    Some(Msg { ts: ev["origin_server_ts"].as_u64().unwrap_or(0), sender: ev["sender"].as_str().unwrap_or("?").into(), body })
}

/// A room's name from its state events: m.room.name, else its alias.
fn name_in(events: &Value) -> (Option<String>, Option<String>) {
    let (mut name, mut alias) = (None, None);
    for e in events.as_array().into_iter().flatten() {
        match e["type"].as_str() {
            Some("m.room.name") => name = e["content"]["name"].as_str().filter(|n| !n.is_empty()).map(str::to_string),
            Some("m.room.canonical_alias") => alias = e["content"]["alias"].as_str().map(str::to_string),
            _ => {}
        }
    }
    (name, alias)
}

/// "@alice:example.org" -> "alice"
pub fn localpart(id: &str) -> &str {
    id.trim_start_matches('@').split(':').next().unwrap_or(id)
}

/// A /sync answer's joined rooms as the page's events.
pub fn sync_events(v: &Value) -> Vec<MxEvent> {
    let mut out = vec![];
    for (id, r) in v["rooms"]["join"].as_object().into_iter().flatten() {
        let t = &r["timeline"];
        let (n1, a1) = name_in(&r["state"]["events"]);
        let (n2, a2) = name_in(&t["events"]);
        // (no name or alias: a direct chat, named by whom it is with)
        let heroes: Vec<&str> = r["summary"]["m.heroes"].as_array().into_iter().flatten().filter_map(|h| h.as_str()).map(localpart).collect();
        let name = n2.or(n1).or(a2).or(a1).or_else(|| (!heroes.is_empty()).then(|| heroes.join(", ")));
        let msgs: Vec<Msg> = t["events"].as_array().into_iter().flatten().filter_map(msg).collect();
        let prev = t["prev_batch"].as_str().map(str::to_string);
        let reset = t["limited"].as_bool().unwrap_or(false);
        if name.is_some() || !msgs.is_empty() || reset {
            out.push(MxEvent::Timeline { room: id.clone(), name, msgs, prev, reset });
        }
    }
    out
}

const FILTER: &str = r#"{"room":{"timeline":{"limit":30},"state":{"lazy_load_members":true}},"presence":{"not_types":["*"]},"account_data":{"not_types":["*"]}}"#;

/// /sync in a loop until `stop`: the first at once, then long polls.
pub fn sync(s: Session, tx: Sender<MxEvent>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut since: Option<String> = None;
        let a = agent(60);
        while !stop.load(Relaxed) {
            let mut url = format!("{}/_matrix/client/v3/sync?filter={}&timeout={}", s.base, enc(FILTER), if since.is_some() { 25000 } else { 0 });
            if let Some(t) = &since {
                url += &format!("&since={}", enc(t));
            }
            match json(a.get(&url).header("Authorization", format!("Bearer {}", s.token)).call()) {
                Ok(v) => {
                    if stop.load(Relaxed) {
                        break;
                    }
                    if since.is_none() {
                        let _ = tx.send(MxEvent::Status(String::new()));
                    }
                    for e in sync_events(&v) {
                        let _ = tx.send(e);
                    }
                    since = v["next_batch"].as_str().map(str::to_string).or(since);
                }
                Err(e) if e.starts_with("M_UNKNOWN_TOKEN") => {
                    let _ = tx.send(MxEvent::LoggedOut);
                    break;
                }
                Err(e) => {
                    let _ = tx.send(MxEvent::Status(format!("sync: {e} (trying again)")));
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        }
    });
}

/// A room's messages before `from`, on a thread: an Older event.
pub fn older(s: Session, room: String, from: String, tx: Sender<MxEvent>) {
    std::thread::spawn(move || {
        let url = format!("{}/_matrix/client/v3/rooms/{}/messages?dir=b&limit=30&from={}", s.base, enc(&room), enc(&from));
        match json(agent(30).get(&url).header("Authorization", format!("Bearer {}", s.token)).call()) {
            Ok(v) => {
                let chunk = v["chunk"].as_array().cloned().unwrap_or_default();
                // (newest first: turned round; no more when it is empty)
                let msgs: Vec<Msg> = chunk.iter().rev().filter_map(msg).collect();
                let prev = if chunk.is_empty() { None } else { v["end"].as_str().map(str::to_string) };
                let _ = tx.send(MxEvent::Older { room, msgs, prev });
            }
            Err(e) => {
                let _ = tx.send(MxEvent::Status(format!("older messages: {e}")));
                let _ = tx.send(MxEvent::Older { room, msgs: vec![], prev: Some(from) });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_answers() {
        let v: Value = serde_json::from_str(r#"{"next_batch":"s1","rooms":{"join":{
            "!a:x.org":{"state":{"events":[{"type":"m.room.name","content":{"name":"Lobby"}}]},
                "timeline":{"limited":true,"prev_batch":"p1","events":[
                    {"type":"m.room.message","sender":"@bob:x.org","origin_server_ts":1000,"content":{"msgtype":"m.text","body":"hi"}},
                    {"type":"m.room.member","sender":"@bob:x.org","content":{}},
                    {"type":"m.room.message","sender":"@amy:x.org","origin_server_ts":2000,"content":{"msgtype":"m.emote","body":"waves"}},
                    {"type":"m.room.message","sender":"@amy:x.org","content":{}},
                    {"type":"m.room.encrypted","sender":"@eve:x.org","origin_server_ts":3000,"content":{"ciphertext":"..."}}]}},
            "!dm:x.org":{"summary":{"m.heroes":["@carol:y.net"]},"timeline":{"events":[]}}}}}"#).unwrap();
        let e = sync_events(&v);
        assert_eq!(e.len(), 2);
        let lobby = e.iter().find_map(|e| match e { MxEvent::Timeline { room, name, msgs, prev, reset } if room == "!a:x.org" => Some((name, msgs, prev, reset)), _ => None }).unwrap();
        assert_eq!(lobby.0.as_deref(), Some("Lobby"));
        assert_eq!(lobby.1.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), ["hi", "* waves", "🔒 (encrypted: not readable here)"]);
        assert_eq!((lobby.2.as_deref(), *lobby.3), (Some("p1"), true));
        assert!(e.iter().any(|e| matches!(e, MxEvent::Timeline { name: Some(n), .. } if n == "carol")));
    }

    #[test]
    fn plumbing() {
        assert_eq!(enc("!abc:x.org"), "%21abc%3Ax.org");
        assert_eq!(localpart("@alice:example.org"), "alice");
        let s = Session { base: "https://m.x.org".into(), user_id: "@a:x.org".into(), token: "syt_1".into() };
        assert_eq!(Session::parse(&s.text()), Some(s));
        assert_eq!(Session::parse("base=x\n"), None);
    }
}
