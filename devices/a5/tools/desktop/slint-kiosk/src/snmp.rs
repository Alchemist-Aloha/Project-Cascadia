// SNMPv3 poller: one GET of the system group per interval, over snmp2's USM
// (SHA-1 auth, AES-128 privacy, pure-Rust crypto).
//
// Config: /etc/cascadia/kiosk-snmp.conf (or $KIOSK_SNMP_CONF), key = value:
//   host = 192.168.1.1        # required
//   port = 161
//   user = kiosk              # required
//   auth_pass = ...           # set: SHA-1 auth (authNoPriv); unset: noAuthNoPriv
//   priv_pass = ...           # set (with auth_pass): AES-128 privacy (authPriv)
//   interval = 5              # seconds
// It holds the keys' passwords: keep it chmod 600.
use snmp2::{v3, Oid, SyncSession, Value};
use std::time::Duration;

pub const CONF: &str = "/etc/cascadia/kiosk-snmp.conf";
// sysDescr, sysUpTime, sysName, sysLocation (.0 instances)
const OIDS: [[u64; 9]; 4] = [
    [1, 3, 6, 1, 2, 1, 1, 1, 0],
    [1, 3, 6, 1, 2, 1, 1, 3, 0],
    [1, 3, 6, 1, 2, 1, 1, 5, 0],
    [1, 3, 6, 1, 2, 1, 1, 6, 0],
];

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SysInfo {
    pub descr: String,
    pub uptime: String,
    pub name: String,
    pub location: String,
}

#[derive(Debug, PartialEq)]
pub struct Conf {
    pub target: String,
    user: String,
    auth_pass: Option<String>,
    priv_pass: Option<String>,
    pub interval: Duration,
}

pub fn parse_conf(text: &str) -> Result<Conf, String> {
    let (mut host, mut port, mut user, mut auth, mut prv, mut every) = (None, 161u16, None, None, None, 5u64);
    for (n, line) in text.lines().enumerate() {
        let line = line.split_once('#').map_or(line, |(l, _)| l).trim();
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once('=').ok_or(format!("line {}: expected key = value", n + 1))?;
        let v = v.trim().to_string();
        let bad = |what| format!("line {}: bad {what}", n + 1);
        match k.trim() {
            "host" => host = Some(v),
            "port" => port = v.parse().map_err(|_| bad("port"))?,
            "user" => user = Some(v),
            "auth_pass" => auth = Some(v),
            "priv_pass" => prv = Some(v),
            "interval" => every = v.parse().ok().filter(|&s| s > 0).ok_or_else(|| bad("interval"))?,
            other => return Err(format!("line {}: unknown key {other}", n + 1)),
        }
    }
    // RFC 3414: the password-to-key algorithm needs at least 8 characters
    for p in [&auth, &prv].into_iter().flatten() {
        if p.len() < 8 {
            return Err("auth_pass/priv_pass must be at least 8 characters".into());
        }
    }
    if prv.is_some() && auth.is_none() {
        return Err("priv_pass needs auth_pass (there is no noAuthPriv)".into());
    }
    let host = host.ok_or("host is not set")?;
    // an IPv6 literal needs brackets in host:port
    let target = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    Ok(Conf { target, user: user.ok_or("user is not set")?, auth_pass: auth, priv_pass: prv, interval: Duration::from_secs(every) })
}

fn security(c: &Conf) -> v3::Security {
    let s = v3::Security::new(c.user.as_bytes(), c.auth_pass.as_deref().unwrap_or("").as_bytes());
    match (&c.auth_pass, &c.priv_pass) {
        (None, _) => s.with_auth(v3::Auth::NoAuthNoPriv),
        (Some(_), None) => s.with_auth_protocol(v3::AuthProtocol::Sha1).with_auth(v3::Auth::AuthNoPriv),
        (Some(_), Some(p)) => s.with_auth_protocol(v3::AuthProtocol::Sha1).with_auth(v3::Auth::AuthPriv {
            cipher: v3::Cipher::Aes128,
            privacy_password: p.as_bytes().to_vec(),
        }),
    }
}

pub fn uptime(ticks: u32) -> String {
    let s = ticks / 100;
    let (d, h, m, s) = (s / 86400, s / 3600 % 24, s / 60 % 60, s % 60);
    if d > 0 { format!("{d}d {h:02}:{m:02}:{s:02}") } else { format!("{h:02}:{m:02}:{s:02}") }
}

fn text(v: &Value) -> String {
    match v {
        Value::OctetString(b) => String::from_utf8_lossy(b).trim().to_string(),
        Value::Timeticks(t) => uptime(*t),
        Value::NoSuchObject | Value::NoSuchInstance | Value::EndOfMibView => "—".into(),
        other => format!("{other:?}"),
    }
}

pub struct Poller {
    conf: Conf,
    sess: Option<SyncSession>,
}

impl Poller {
    pub fn new(conf: Conf) -> Self {
        Poller { conf, sess: None }
    }

    /// One GET of the system group.  The session (and its discovered engine
    /// ID, boots and time) is kept between polls and rebuilt after any error,
    /// so an agent that restarts or goes away comes back on its own.
    pub fn poll(&mut self) -> Result<SysInfo, String> {
        let r = self.try_poll();
        if r.is_err() {
            self.sess = None;
        }
        r
    }

    fn try_poll(&mut self) -> Result<SysInfo, String> {
        if self.sess.is_none() {
            let mut s = SyncSession::new_v3(&self.conf.target, Some(Duration::from_secs(2)), 0, security(&self.conf))
                .map_err(|e| format!("{}: {e}", self.conf.target))?;
            s.init().map_err(|e| format!("engine discovery: {e}"))?;
            self.sess = Some(s);
        }
        let sess = self.sess.as_mut().unwrap();
        let oids: Vec<Oid> = OIDS.iter().map(|o| Oid::from(o).unwrap()).collect();
        let refs: Vec<&Oid> = oids.iter().collect();
        // AuthUpdated: the agent's boots/time moved (it restarted); snmp2 took
        // the new values, so the request is sent once more
        let mut tries = 0;
        let pdu = loop {
            match sess.get_many(&refs) {
                Err(snmp2::Error::AuthUpdated) if tries < 2 => tries += 1,
                r => break r.map_err(|e| format!("get: {e}"))?,
            }
        };
        if pdu.error_status != 0 {
            return Err(format!("agent error-status {}", pdu.error_status));
        }
        let mut vals: Vec<String> = pdu.varbinds.map(|(_, v)| text(&v)).collect();
        vals.resize(4, "—".into());
        let mut v = vals.into_iter();
        Ok(SysInfo { descr: v.next().unwrap(), uptime: v.next().unwrap(), name: v.next().unwrap(), location: v.next().unwrap() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conf_levels_and_errors() {
        let c = parse_conf("host = 10.0.0.1  # router\nuser=k\nauth_pass=abcdefgh\npriv_pass=12345678\ninterval=3").unwrap();
        assert_eq!(c.target, "10.0.0.1:161");
        assert_eq!(c.interval, Duration::from_secs(3));
        assert_eq!((c.auth_pass.as_deref(), c.priv_pass.as_deref()), (Some("abcdefgh"), Some("12345678")));
        assert_eq!(parse_conf("host=::1\nport=1161\nuser=k").unwrap().target, "[::1]:1161");
        assert!(parse_conf("host=h\nuser=k\npriv_pass=12345678").is_err());
        assert!(parse_conf("host=h\nuser=k\nauth_pass=short").is_err());
        assert!(parse_conf("user=k").is_err());
        assert!(parse_conf("host=h\nuser=k\nbogus=1").is_err());
    }

    #[test]
    fn uptime_format() {
        assert_eq!(uptime(0), "00:00:00");
        assert_eq!(uptime(100 * (86400 * 2 + 3600 + 61)), "2d 01:01:01");
    }
}
