// Cascadia panel: a Material 3 front end for the iPad's helpers (wifi,
// bluetooth, ios, apk, poweroff) and the backlight, with the clock and the
// helpers' tty output.  Drawn by Slint's linuxkms backend on the GPU.
slint::include_modules!();

use slint::{Model, ModelRc, SharedString, VecModel};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BL: &str = "/sys/class/backlight/apple-pmu-wled/";
const TERM_LINES: usize = 200;
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// One argument for `sh -c`: single-quoted, so an SSID or a password is data.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The command line for a helper call; only known helpers, args always quoted.
fn helper_cmd(helper: &str, sub: &str, args: &[String]) -> Option<String> {
    if !matches!(helper, "wifi" | "bluetooth" | "ios" | "apk") {
        return None;
    }
    let mut c = format!("{helper} {}", sh_quote(sub));
    for a in args {
        c.push(' ');
        c.push_str(&sh_quote(a));
    }
    // apk asks nothing on a terminal-less run, but say so explicitly
    if helper == "apk" && matches!(sub, "add" | "del" | "upgrade") {
        c.push_str(" --no-progress");
    }
    Some(c)
}

/// `wifi scan`: "  -54 dBm  2412 MHz  WPA2  name with spaces"
fn parse_wifi(out: &str) -> Vec<NetRow> {
    out.lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.len() < 6 || w[1] != "dBm" || w[3] != "MHz" {
                return None;
            }
            // the SSID is everything after the 5th field, spaces kept
            let mut rest = l.trim_start();
            for _ in 0..5 {
                rest = rest.split_once(char::is_whitespace)?.1.trim_start();
            }
            Some(NetRow { ssid: rest.into(), detail: format!("{} dBm · {} · {}", w[0], w[2], w[4]).into() })
        })
        .collect()
}

/// `bluetooth scan`: "AA:BB:CC:DD:EE:FF  name"
fn parse_bt(out: &str) -> Vec<DevRow> {
    out.lines()
        .filter_map(|l| {
            let (addr, name) = l.trim().split_once(char::is_whitespace)?;
            (addr.len() == 17 && addr.matches(':').count() == 5)
                .then(|| DevRow { addr: addr.into(), name: name.trim().into() })
        })
        .collect()
}

/// `apk search -v`: "name-1.2.3-r0 - description"
fn parse_apk(out: &str) -> Vec<PkgRow> {
    out.lines()
        .filter_map(|l| {
            let (full, desc) = l.split_once(" - ")?;
            // name-version-rN: drop the last two dash-separated parts
            let mut parts: Vec<&str> = full.rsplitn(3, '-').collect();
            let name = if parts.len() == 3 { parts.pop()? } else { full };
            Some(PkgRow { name: name.into(), desc: desc.into() })
        })
        .take(100)
        .collect()
}

fn local_time() -> (String, String) {
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August",
        "September", "October", "November", "December"];
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (
            format!("{:02}:{:02}", tm.tm_hour, tm.tm_min),
            format!("{} {} {}", DAYS[tm.tm_wday as usize % 7], tm.tm_mday, MONTHS[tm.tm_mon as usize % 12]),
        )
    }
}

fn read_num(f: &str) -> Option<f32> {
    std::fs::read_to_string(format!("{BL}{f}")).ok()?.trim().parse().ok()
}

fn sysinfo() -> String {
    let up = std::fs::read_to_string("/proc/uptime").ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok()).unwrap_or(0.0) as u64;
    let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let kb = |k: &str| mem.lines().find(|l| l.starts_with(k))
        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or(0);
    let root = std::fs::read_to_string("/proc/mounts").ok()
        .and_then(|m| m.lines().find(|l| l.split(' ').nth(1) == Some("/")).map(|l| l.split(' ').next().unwrap_or("").to_string()))
        .unwrap_or_default();
    format!("up {}h {:02}m · memory {} / {} MiB free · root {}",
        up / 3600, up / 60 % 60, kb("MemAvailable:") / 1024, kb("MemTotal:") / 1024, root)
}

// ---- Home page: CPU, memory, sensors, battery, ssh logins ----

fn read_trim(p: impl AsRef<std::path::Path>) -> String {
    std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// (busy, total) jiffies of each `cpu*` line of /proc/stat, the aggregate first.
fn cpu_times(stat: &str) -> Vec<(u64, u64)> {
    stat.lines().take_while(|l| l.starts_with("cpu")).map(|l| {
        let v: Vec<u64> = l.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
        let total: u64 = v.iter().sum();
        let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0); // idle + iowait
        (total.saturating_sub(idle), total)
    }).collect()
}

fn cpu_usage(prev: &[(u64, u64)], now: &[(u64, u64)]) -> Vec<f32> {
    now.iter().zip(prev).map(|(n, p)| {
        let t = n.1.saturating_sub(p.1);
        if t == 0 { 0.0 } else { n.0.saturating_sub(p.0) as f32 / t as f32 }
    }).collect()
}

/// (ppid, start time in clock ticks) from /proc/PID/stat; comm may hold spaces and ')'.
fn stat_ppid_start(stat: &str) -> Option<(i32, u64)> {
    let f: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    Some((f.get(1)?.parse().ok()?, f.get(19)?.parse().ok()?))
}

fn dur(secs: u64) -> String {
    if secs >= 3600 { format!("{}h {:02}m", secs / 3600, secs / 60 % 60) } else { format!("{}m {:02}s", secs / 60, secs % 60) }
}

fn mem_stats() -> (f32, String) {
    let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let kb = |k: &str| mem.lines().find(|l| l.starts_with(k))
        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or(0);
    let (total, avail) = (kb("MemTotal:"), kb("MemAvailable:"));
    let used = total.saturating_sub(avail);
    let swap = kb("SwapTotal:").saturating_sub(kb("SwapFree:"));
    (if total == 0 { 0.0 } else { used as f32 / total as f32 },
     format!("{} / {} MiB used\n{} MiB cache · {} MiB swap", used / 1024, total / 1024, kb("Cached:") / 1024, swap / 1024))
}

fn temps() -> Vec<KV> {
    let mut v: Vec<KV> = std::fs::read_dir("/sys/class/thermal").into_iter().flatten().flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("thermal_zone"))
        .filter_map(|e| {
            let t: f32 = read_trim(e.path().join("temp")).parse().ok()?;
            Some(KV { k: read_trim(e.path().join("type")).into(), v: format!("{:.1} °C", t / 1000.0).into() })
        }).collect();
    v.sort_by(|a, b| a.k.cmp(&b.k));
    v
}

fn power() -> String {
    std::fs::read_dir("/sys/class/power_supply").into_iter().flatten().flatten()
        .find(|e| read_trim(e.path().join("type")) == "Battery")
        .map(|e| format!("Battery {}% · {}", read_trim(e.path().join("capacity")), read_trim(e.path().join("status"))))
        .unwrap_or_default()
}

/// Logged-in ssh sessions: the processes whose parent is the ssh server
/// (dropbear's per-connection child, or sshd's), named by their environment.
fn ssh_sessions(uptime: f64) -> Vec<KV> {
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let mut v = vec![];
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let pid = e.file_name();
        if !pid.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) { continue }
        let Some((ppid, start)) = stat_ppid_start(&read_trim(e.path().join("stat"))) else { continue };
        if !matches!(read_trim(format!("/proc/{ppid}/comm")).as_str(), "dropbear" | "sshd" | "sshd-session") { continue }
        let env = std::fs::read(e.path().join("environ")).unwrap_or_default();
        let var = |k: &str| env.split(|&b| b == 0).find_map(|kv| kv.strip_prefix(k.as_bytes()))
            .map(|x| String::from_utf8_lossy(x).into_owned());
        let Some(client) = var("SSH_CLIENT=") else { continue };
        let user = var("USER=").or_else(|| var("LOGNAME=")).unwrap_or_else(|| "?".into());
        let ip = client.split(' ').next().unwrap_or("");
        let cmd = String::from_utf8_lossy(&std::fs::read(e.path().join("cmdline")).unwrap_or_default())
            .replace('\0', " ").trim().to_string();
        let what = if cmd.starts_with('-') { "interactive shell".to_string() } else { cmd };
        let age = (uptime as u64).saturating_sub(start / hz);
        v.push((start, KV { k: format!("{user}@{ip}").into(), v: format!("{} · {what}", dur(age)).into() }));
    }
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|x| x.1).collect()
}

/// Every sensor sysfs shows, in readable units, grouped by device: IIO
/// (raw x scale + offset), hwmon, thermal zones and power supplies.  `sys` is
/// /sys (a fixture in the test).  Generic, so a sensor that gets a driver
/// later appears by itself.
fn sensor_groups(sys: &std::path::Path) -> Groups {
    let dirs = |p: &str| -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(sys.join(p)).into_iter().flatten().flatten().map(|e| e.path()).collect();
        v.sort();
        v
    };
    let num = |p: std::path::PathBuf| -> Option<f64> { read_trim(p).parse().ok() };
    let mut out = Vec::new();
    for d in dirs("bus/iio/devices") {
        let mut names: Vec<String> = std::fs::read_dir(&d).into_iter().flatten().flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_suffix("_raw").map(String::from)).collect();
        names.sort();
        let mut rows = Vec::new();
        for ch in names {
            let Some(raw) = num(d.join(format!("{ch}_raw"))) else { continue };
            // a channel's scale, or its type's shared one (in_accel_x -> in_accel)
            let ty = ch.rsplit_once('_').map(|x| x.0).unwrap_or(&ch);
            let scale = num(d.join(format!("{ch}_scale"))).or_else(|| num(d.join(format!("{ty}_scale"))));
            let Some(scale) = scale else {
                // no scale: counts, not a unit (the light sensor's raw channels)
                rows.push((ch.trim_start_matches("in_").replace('_', " "), format!("{raw} counts")));
                continue;
            };
            let off = num(d.join(format!("{ch}_offset"))).unwrap_or(0.0);
            let v = (raw + off) * scale;
            let (unit, v) = match ty.trim_start_matches("in_") {
                "accel" => ("m/s²", v),
                "anglvel" => ("rad/s", v),
                "magn" => ("G", v),
                "illuminance" => ("lx", v),
                "temp" => ("°C", v / 1000.0),
                "pressure" => ("kPa", v),
                _ => ("", v),
            };
            rows.push((ch.trim_start_matches("in_").replace('_', " "), format!("{v:.3} {unit}")));
        }
        // values the driver already worked out (the light sensor's lux)
        let mut inputs: Vec<String> = std::fs::read_dir(&d).into_iter().flatten().flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_suffix("_input").map(String::from)).collect();
        inputs.sort();
        for ch in inputs {
            let Some(v) = num(d.join(format!("{ch}_input"))) else { continue };
            let unit = if ch.contains("illuminance") { "lx" } else { "" };
            rows.push((ch.trim_start_matches("in_").replace('_', " "), format!("{v} {unit}").trim_end().to_string()));
        }
        if let Some(f) = num(d.join("sampling_frequency")) {
            rows.push(("sample rate".into(), format!("{f} Hz")));
        }
        out.push((format!("{} (IIO)", read_trim(d.join("name"))), rows));
    }
    for d in dirs("class/hwmon") {
        let mut files: Vec<String> = std::fs::read_dir(&d).into_iter().flatten().flatten()
            .filter_map(|e| e.file_name().to_str().filter(|n| n.ends_with("_input")).map(String::from)).collect();
        files.sort();
        let rows: Vec<_> = files.iter().filter_map(|f| {
            let v = num(d.join(f))?;
            let base = f.trim_end_matches("_input");
            let label = Some(read_trim(d.join(format!("{base}_label")))).filter(|l| !l.is_empty()).unwrap_or(base.to_string());
            let val = match base.trim_end_matches(|c: char| c.is_ascii_digit()) {
                "in" => format!("{:.3} V", v / 1000.0),
                "curr" => format!("{v:.0} mA"),
                "temp" => format!("{:.1} °C", v / 1000.0),
                "power" => format!("{:.3} W", v / 1e6),
                "fan" => format!("{v:.0} rpm"),
                _ => format!("{v}"),
            };
            Some((label, val))
        }).collect();
        if !rows.is_empty() {
            out.push((format!("{} (hwmon)", read_trim(d.join("name"))), rows));
        }
    }
    let zones: Vec<_> = dirs("class/thermal").into_iter().filter(|d| d.join("temp").exists())
        .filter_map(|d| Some((read_trim(d.join("type")), format!("{:.1} °C", num(d.join("temp"))? / 1000.0)))).collect();
    if !zones.is_empty() {
        out.push(("Thermal zones".into(), zones));
    }
    for d in dirs("class/power_supply") {
        let rows: Vec<_> = read_trim(d.join("uevent")).lines().filter_map(|l| {
            let (k, v) = l.strip_prefix("POWER_SUPPLY_")?.split_once('=')?;
            if k == "NAME" || k == "TYPE" { return None; }
            let n: Option<f64> = v.parse().ok();
            let val = match (k, n) {
                (k, Some(n)) if k.starts_with("VOLTAGE") => format!("{:.3} V", n / 1e6),
                (k, Some(n)) if k.starts_with("CURRENT") || k == "INPUT_CURRENT_LIMIT" => format!("{:.0} mA", n / 1000.0),
                (k, Some(n)) if k.starts_with("CHARGE") => format!("{:.0} mAh", n / 1000.0),
                (k, Some(n)) if k.starts_with("POWER") => format!("{:.3} W", n / 1e6),
                ("TEMP", Some(n)) => format!("{:.1} °C", n / 10.0),
                ("CAPACITY", Some(n)) => format!("{n} %"),
                ("ONLINE" | "PRESENT", Some(n)) => (if n != 0.0 { "yes" } else { "no" }).into(),
                _ => v.to_string(),
            };
            Some((k.to_lowercase().replace('_', " "), val))
        }).collect();
        out.push((format!("{} (power supply)", d.file_name().unwrap_or_default().to_string_lossy()), rows));
    }
    out
}

/// Raises every IIO device's sample rate to the slowest it offers at or above
/// `hz`; returns the files and the values to put back.
fn iio_rates_up(sys: &std::path::Path, hz: f64) -> Vec<(std::path::PathBuf, String)> {
    let mut saved = Vec::new();
    for d in std::fs::read_dir(sys.join("bus/iio/devices")).into_iter().flatten().flatten().map(|e| e.path()) {
        let f = d.join("sampling_frequency");
        let cur = read_trim(&f);
        let Ok(c) = cur.parse::<f64>() else { continue };
        // only the slow ones (the LIS3DSH's 3 Hz): a gyro already at 95 Hz
        // would settle for a shorter time, as its driver waits in samples
        if c >= hz / 2.0 {
            continue;
        }
        let pick = read_trim(d.join("sampling_frequency_available")).split_whitespace()
            .filter_map(|x| x.parse::<f64>().ok()).filter(|&x| x >= hz).fold(f64::INFINITY, f64::min);
        if pick.is_finite() && pick > c && std::fs::write(&f, format!("{pick}")).is_ok() {
            saved.push((f, cur));
        }
    }
    saved
}

type Groups = Vec<(String, Vec<(String, String)>)>;

/// Each group into the column with fewer rows so far: two columns of about one height.
fn split_columns(g: Groups) -> (Groups, Groups) {
    let (mut l, mut r, mut hl, mut hr) = (Vec::new(), Vec::new(), 0, 0);
    for x in g {
        let h = x.1.len() + 2; // the title and the card's padding count as rows
        if hl <= hr { hl += h; l.push(x) } else { hr += h; r.push(x) }
    }
    (l, r)
}

/// Into the model in place when only the values changed, so the cards are not rebuilt.
fn show_groups(model: &ModelRc<SGroup>, g: Groups) {
    let Some(groups) = model.as_any().downcast_ref::<VecModel<SGroup>>() else { return };
    let kv = |r: &[(String, String)]| -> Vec<KV> { r.iter().map(|(k, v)| KV { k: k.into(), v: v.into() }).collect() };
    let same = g.len() == groups.row_count()
        && g.iter().enumerate().all(|(i, (t, r))| groups.row_data(i).is_some_and(|x| x.title == t.as_str() && x.rows.row_count() == r.len()));
    if !same {
        groups.set_vec(g.iter().map(|(t, r)| SGroup { title: t.into(), rows: ModelRc::new(VecModel::from(kv(r))) }).collect::<Vec<_>>());
        return;
    }
    for (i, (_, r)) in g.iter().enumerate() {
        let rows = groups.row_data(i).unwrap().rows;
        for (j, x) in kv(r).into_iter().enumerate() {
            if rows.row_data(j).as_ref() != Some(&x) {
                rows.set_row_data(j, x);
            }
        }
    }
}

const KMSG_LINES: usize = 500;

/// One /dev/kmsg record ("6,339,5468256,-;text\n KEY=val...") -> (level, "[  5.468256] text").
fn kmsg_line(rec: &str) -> Option<(u8, String)> {
    let (head, rest) = rec.split_once(';')?;
    let mut f = head.split(',');
    let level = (f.next()?.parse::<u32>().ok()? & 7) as u8;
    let us: u64 = f.nth(1)?.parse().ok()?;
    let msg = rest.split('\n').next().unwrap_or("");
    Some((level, format!("[{:>5}.{:06}] {msg}", us / 1_000_000, us % 1_000_000)))
}

/// The kernel log, read without blocking: the whole ring on the first read, new records after.
struct Kmsg {
    f: Option<std::fs::File>,
    lines: VecDeque<(u8, String)>,
}

impl Kmsg {
    /// Reads what is new; returns how many lines were.
    fn drain(&mut self) -> usize {
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;
        if self.f.is_none() {
            self.f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open("/dev/kmsg").ok();
        }
        let Some(f) = self.f.as_mut() else { return 0 };
        let mut buf = [0u8; 8192];
        let mut got = 0;
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(l) = kmsg_line(&String::from_utf8_lossy(&buf[..n])) {
                        self.lines.push_back(l);
                        got += 1;
                    }
                }
                // EPIPE: the ring wrapped past us; the next read goes on from the oldest kept
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
                Err(_) => break, // EAGAIN: nothing more
            }
        }
        while self.lines.len() > KMSG_LINES {
            self.lines.pop_front();
        }
        got
    }
    /// The last `n` lines that pass the filter (all of them for usize::MAX).
    fn shown(&self, warn_only: bool, n: usize) -> impl Iterator<Item = SharedString> + '_ {
        self.lines.iter().skip(self.lines.len().saturating_sub(n)).filter(move |l| !warn_only || l.0 <= 4).map(|l| l.1.as_str().into())
    }
}

/// Appends a line to a log's model, dropping the oldest past `cap`: rows are
/// added and removed one at a time, so the ListView updates only those.
fn push_capped(m: &VecModel<SharedString>, l: SharedString, cap: usize) {
    m.push(l);
    while m.row_count() > cap {
        m.remove(0);
    }
}

struct Term {
    lines: Rc<VecModel<SharedString>>,
}

impl Term {
    fn push(&mut self, l: &str) {
        // drop ANSI colour codes some tools emit
        let mut s = String::with_capacity(l.len());
        let mut esc = false;
        for c in l.chars() {
            match (esc, c) {
                (false, '\x1b') => esc = true,
                (true, c) if c.is_ascii_alphabetic() => esc = false,
                (true, _) => {}
                (false, '\r') => {}
                (false, c) => s.push(c),
            }
        }
        push_capped(&self.lines, s.into(), TERM_LINES);
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    let term = Rc::new(std::cell::RefCell::new(Term { lines: Rc::new(VecModel::default()) }));
    let running: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None)); // pid of the job's group

    let nets = Rc::new(VecModel::<NetRow>::default());
    let devs = Rc::new(VecModel::<DevRow>::default());
    let pkgs = Rc::new(VecModel::<PkgRow>::default());
    ui.set_nets(ModelRc::from(nets.clone()));
    ui.set_devs(ModelRc::from(devs.clone()));
    ui.set_pkgs(ModelRc::from(pkgs.clone()));

    {
        let mut t = term.borrow_mut();
        t.push("Cascadia panel. Helper output appears here.");
        ui.set_term_lines(ModelRc::from(t.lines.clone()));
    }

    // ---- the job runner: one command at a time, output streamed ----
    let start = {
        let ui_weak = ui.as_weak();
        let term = term.clone();
        let running = running.clone();
        move |cmd: String| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if running.lock().unwrap().is_some() {
                return;
            }
            term.borrow_mut().push(&format!("$ {cmd}"));
            ui.set_term_serial(ui.get_term_serial() + 1);
            let child = Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("exec 2>&1; {cmd}"))
                .env("PATH", PATH)
                .env("TERM", "dumb")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    term.borrow_mut().push(&format!("cannot run: {e}"));
                    ui.set_term_serial(ui.get_term_serial() + 1);
                    return;
                }
            };
            *running.lock().unwrap() = Some(child.id() as i32);
            ui.set_busy(true);
            ui.set_busy_cmd(cmd.clone().into());
            let out = child.stdout.take().unwrap();
            let weak = ui.as_weak();
            let running = running.clone();
            std::thread::spawn(move || {
                let mut all = String::new();
                for line in BufReader::new(out).lines() {
                    let Ok(line) = line else { break };
                    all.push_str(&line);
                    all.push('\n');
                    let _ = weak.upgrade_in_event_loop(move |ui| ui.invoke_append(line.into()));
                }
                let status = child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
                *running.lock().unwrap() = None;
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.invoke_append(format!("[exit {status}]").into());
                    ui.set_busy(false);
                    ui.invoke_finished(cmd.into(), all.into());
                });
            });
        }
    };

    // Rust-side callbacks the runner thread calls through the event loop
    {
        let term = term.clone();
        let weak = ui.as_weak();
        ui.on_append(move |line| {
            term.borrow_mut().push(&line);
            if let Some(ui) = weak.upgrade() {
                ui.set_term_serial(ui.get_term_serial() + 1);
            }
        });
    }
    {
        let (nets, devs, pkgs) = (nets.clone(), devs.clone(), pkgs.clone());
        ui.on_finished(move |cmd, out| {
            if cmd.starts_with("wifi 'scan'") {
                nets.set_vec(parse_wifi(&out));
            } else if cmd.starts_with("bluetooth 'scan'") {
                devs.set_vec(parse_bt(&out));
            } else if cmd.starts_with("apk 'search'") {
                pkgs.set_vec(parse_apk(&out));
            }
        });
    }

    let start = Rc::new(start);
    {
        let start = start.clone();
        ui.on_run(move |cmd| start(cmd.to_string()));
    }
    {
        let start = start.clone();
        let weak = ui.as_weak();
        let term = term.clone();
        ui.on_run_helper(move |helper, sub, args| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            match helper_cmd(&helper, &sub, &args) {
                Some(c) => start(c),
                None => {
                    term.borrow_mut().push(&format!("not a helper: {helper}"));
                    if let Some(ui) = weak.upgrade() {
                        ui.set_term_serial(ui.get_term_serial() + 1);
                    }
                }
            }
        });
    }
    {
        let running = running.clone();
        ui.on_stop(move || {
            if let Some(pid) = *running.lock().unwrap() {
                // the whole group: sh and whatever it started
                unsafe { libc::kill(-pid, libc::SIGTERM) };
            }
        });
    }
    {
        let term = term.clone();
        let weak = ui.as_weak();
        ui.on_clear(move || {
            term.borrow().lines.set_vec(Vec::new());
            if let Some(ui) = weak.upgrade() {
                ui.set_term_serial(ui.get_term_serial() + 1);
            }
        });
    }

    // ---- on-screen keyboard -> key events for the focused field ----
    {
        let weak = ui.as_weak();
        let send = move |text: SharedString| {
            if let Some(ui) = weak.upgrade() {
                use slint::platform::WindowEvent;
                ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                ui.window().dispatch_event(WindowEvent::KeyReleased { text });
            }
        };
        let send = Rc::new(send);
        let s = send.clone();
        ui.on_kb_key(move |k| s(k));
        let s = send.clone();
        ui.on_kb_backspace(move || s(slint::platform::Key::Backspace.into()));
        let s = send.clone();
        ui.on_kb_enter(move || s(slint::platform::Key::Return.into()));
    }

    // ---- backlight ----
    if let (Some(max), Some(cur)) = (read_num("max_brightness"), read_num("brightness")) {
        ui.set_brightness_max(max);
        ui.set_brightness(cur);
    }
    ui.on_set_brightness(|v| {
        let _ = std::fs::write(format!("{BL}brightness"), format!("{}", v.round().max(1.0) as u32));
    });

    // ---- sensors: read on a thread of their own, every `delay` while the page shows ----
    // An IIO read waits for the chip's next sample: 1.3 s at the LIS3DSH's
    // 3 Hz default, on the UI thread a frozen panel.  While the page shows,
    // the rates go up to 100 Hz (40 ms a read), and back when it is left.
    let sensors_on = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sensor_ms = Arc::new(std::sync::atomic::AtomicU64::new(1000));
    let sensor_kick = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        use std::sync::atomic::Ordering::Relaxed;
        let (on, ms, kick) = (sensors_on.clone(), sensor_ms.clone(), sensor_kick.clone());
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let sys = std::path::Path::new("/sys");
            let mut saved: Vec<(std::path::PathBuf, String)> = Vec::new();
            loop {
                if on.load(Relaxed) {
                    if saved.is_empty() {
                        saved = iio_rates_up(sys, 100.0);
                    }
                    let (l, r) = split_columns(sensor_groups(sys));
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        show_groups(&ui.get_sensors_left(), l);
                        show_groups(&ui.get_sensors_right(), r);
                    });
                } else if !saved.is_empty() {
                    for (f, v) in saved.drain(..) {
                        let _ = std::fs::write(f, v);
                    }
                }
                let t0 = std::time::Instant::now();
                while t0.elapsed().as_millis() < ms.load(Relaxed) as u128 && !kick.swap(false, Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });
        ui.set_sensors_left(ModelRc::new(VecModel::<SGroup>::default()));
        ui.set_sensors_right(ModelRc::new(VecModel::<SGroup>::default()));
        let (on, ms, kick) = (sensors_on.clone(), sensor_ms, sensor_kick);
        ui.on_set_sensor_delay(move |s| {
            ms.store((s * 1000.0).max(50.0) as u64, Relaxed);
            on.store(true, Relaxed);
            kick.store(true, Relaxed); // a reading now, not one interval later
        });
    }

    // ---- clock, system line, and the backlight as the buttons change it ----
    let tick = {
        let weak = ui.as_weak();
        let mut n = 0u32;
        let mut prev_cpu = cpu_times(&std::fs::read_to_string("/proc/stat").unwrap_or_default());
        let mut kmsg = Kmsg { f: None, lines: VecDeque::new() };
        let mut kmsg_shown: Option<bool> = None; // the filter last drawn, None: redraw
        let kern = Rc::new(VecModel::<SharedString>::default());
        ui.set_kern_lines(ModelRc::from(kern.clone()));
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let (t, d) = local_time();
            ui.set_time(t.into());
            ui.set_date(d.into());
            // `touch /tmp/panel-snap`: the next tick writes what Slint drew to
            // /tmp/panel.rgba (768x1024 RGBA), for checking the layout remotely
            // (`echo N > /tmp/panel-snap` shows page N first, the snapshot a tick later)
            if let Ok(req) = std::fs::read_to_string("/tmp/panel-snap") {
                let _ = std::fs::remove_file("/tmp/panel-snap");
                if let Ok(p) = req.trim().parse::<i32>() {
                    ui.set_page(p.clamp(0, 8));
                }
                let _ = std::fs::write("/tmp/panel-snap-now", "");
            } else if std::fs::remove_file("/tmp/panel-snap-now").is_ok() {
                if let Ok(px) = ui.window().take_snapshot() {
                    let _ = std::fs::write("/tmp/panel.rgba", px.as_bytes());
                    let _ = std::fs::write("/tmp/panel.size", format!("{} {}", px.width(), px.height()));
                }
            }
            if ui.get_page() == 0 && n % 2 == 0 {
                let now = cpu_times(&std::fs::read_to_string("/proc/stat").unwrap_or_default());
                let u = cpu_usage(&prev_cpu, &now);
                prev_cpu = now;
                let up: f64 = read_trim("/proc/uptime").split(' ').next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
                let load = read_trim("/proc/loadavg");
                let cores: Vec<String> = u.iter().skip(1).enumerate().map(|(i, x)| format!("core {i} {:>3.0}%", x * 100.0)).collect();
                ui.set_cpu(u.first().copied().unwrap_or(0.0));
                ui.set_cpu_detail(format!("{}\nload {}", cores.join(" · "), load.splitn(4, ' ').take(3).collect::<Vec<_>>().join(" ")).into());
                let (m, md) = mem_stats();
                ui.set_mem(m);
                ui.set_mem_detail(md.into());
                ui.set_temps(ModelRc::new(VecModel::from(temps())));
                ui.set_power(power().into());
                ui.set_uptime(format!("up {}", dur(up as u64)).into());
                ui.set_ssh(ModelRc::new(VecModel::from(ssh_sessions(up))));
            }
            sensors_on.store(ui.get_page() == 8, std::sync::atomic::Ordering::Relaxed);
            if ui.get_page() == 7 {
                let warn = ui.get_kern_warn_only();
                let new = kmsg.drain();
                let refilter = kmsg_shown != Some(warn);
                if refilter {
                    kern.set_vec(kmsg.shown(warn, usize::MAX).collect::<Vec<_>>());
                    kmsg_shown = Some(warn);
                } else {
                    for l in kmsg.shown(warn, new) {
                        push_capped(&kern, l, KMSG_LINES);
                    }
                }
                if refilter || new > 0 {
                    ui.set_kern_serial(ui.get_kern_serial() + 1); // LogView follows to the end
                }
            }
            if n % 5 == 0 {
                ui.set_sysinfo(sysinfo().into());
                if let Some(cur) = read_num("brightness") {
                    if (cur - ui.get_brightness()).abs() >= 1.0 {
                        ui.set_brightness(cur);
                    }
                }
            }
            n = n.wrapping_add(1);
        }
    };
    let mut tick = tick;
    tick();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), tick);

    ui.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_keeps_data_data() {
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's; rm -rf /"), "'it'\\''s; rm -rf /'");
        assert_eq!(helper_cmd("wifi", "connect", &["My Net".into(), "p'w".into()]).unwrap(),
            "wifi 'connect' 'My Net' 'p'\\''w'");
        assert!(helper_cmd("rm", "-rf", &[]).is_none());
    }

    #[test]
    fn home_stats() {
        let a = cpu_times("cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0 0 0\nintr 1\n");
        let b = cpu_times("cpu  150 0 150 900 0 0 0 0 0 0\ncpu0 50 0 50 500 0 0 0 0 0 0\n");
        assert_eq!(a, vec![(200, 1000), (100, 500)]);
        assert_eq!(cpu_usage(&a, &b), vec![0.5, 0.0]);
        assert_eq!(stat_ppid_start("411 (a) b) S 410 411 411 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 2345 9"), Some((410, 2345)));
        assert_eq!(dur(3725), "1h 02m");
    }

    #[test]
    fn sensors_from_sysfs() {
        let t = std::env::temp_dir().join(format!("cp-sensors-{}", std::process::id()));
        let w = |p: &str, v: &str| {
            let f = t.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, v).unwrap();
        };
        w("bus/iio/devices/iio:device0/name", "lis3dsh\n");
        w("bus/iio/devices/iio:device0/in_accel_x_raw", "-1000\n");
        w("bus/iio/devices/iio:device0/in_accel_x_scale", "0.000598\n");
        w("bus/iio/devices/iio:device0/sampling_frequency", "3\n");
        w("class/hwmon/hwmon0/name", "battery\n");
        w("class/hwmon/hwmon0/temp1_input", "31300\n");
        w("class/hwmon/hwmon0/temp1_label", "battery\n");
        w("class/hwmon/hwmon0/in0_input", "4226\n");
        w("class/thermal/thermal_zone0/type", "battery\n");
        w("class/thermal/thermal_zone0/temp", "31300\n");
        w("class/power_supply/battery/uevent",
          "DEVTYPE=power_supply\nPOWER_SUPPLY_NAME=battery\nPOWER_SUPPLY_CAPACITY=97\nPOWER_SUPPLY_VOLTAGE_NOW=4226000\nPOWER_SUPPLY_CURRENT_NOW=-46000\nPOWER_SUPPLY_TEMP=313\nPOWER_SUPPLY_STATUS=Discharging\n");
        w("bus/iio/devices/iio:device0/sampling_frequency_available", "3 6 12 25 50 100 400\n");
        let g = sensor_groups(&t);
        let saved = iio_rates_up(&t, 100.0);
        assert_eq!(read_trim(t.join("bus/iio/devices/iio:device0/sampling_frequency")), "100");
        assert_eq!(saved[0].1, "3"); // the rate it had, to put back
        assert!(iio_rates_up(&t, 100.0).is_empty()); // already there: nothing to restore
        let _ = std::fs::remove_dir_all(&t);
        let (l, r) = split_columns(g.clone());
        assert_eq!((l.len(), r.len()), (2, 2)); // 2+2 rows | 2+2 | 1+2 | 5+2 -> [iio, thermal] [hwmon, battery]
        assert_eq!(l[1].0, "Thermal zones");
        let s = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(g[0], ("lis3dsh (IIO)".into(), vec![s("accel x", "-0.598 m/s²"), s("sample rate", "3 Hz")]));
        assert_eq!(g[1], ("battery (hwmon)".into(), vec![s("in0", "4.226 V"), s("battery", "31.3 °C")]));
        assert_eq!(g[2], ("Thermal zones".into(), vec![s("battery", "31.3 °C")]));
        assert_eq!(g[3], ("battery (power supply)".into(), vec![s("capacity", "97 %"), s("voltage now", "4.226 V"),
            s("current now", "-46 mA"), s("temp", "31.3 °C"), s("status", "Discharging")]));
    }

    #[test]
    fn kmsg_records() {
        assert_eq!(kmsg_line("6,339,5468256,-;apple_ftl: ftl0p2 = Linux\n SUBSYSTEM=block\n"),
            Some((6, "[    5.468256] apple_ftl: ftl0p2 = Linux".into())));
        // facility 1 (user) level 4: written to /dev/kmsg as "<12>..."
        assert_eq!(kmsg_line("12,900,34317023,-;P105: x\n").map(|l| l.0), Some(4));
        assert_eq!(kmsg_line("garbage"), None);
        let k = Kmsg { f: None, lines: [(3, "e".to_string()), (6, "i".to_string())].into() };
        assert_eq!(k.shown(true, usize::MAX).collect::<Vec<_>>(), vec![SharedString::from("e")]);
        assert_eq!(k.shown(false, 1).collect::<Vec<_>>(), vec![SharedString::from("i")]);
        let m = VecModel::default();
        for l in ["a", "b", "c"] {
            push_capped(&m, l.into(), 2);
        }
        assert_eq!(m.iter().collect::<Vec<_>>(), vec![SharedString::from("b"), SharedString::from("c")]);
    }

    #[test]
    fn parsers() {
        let w = parse_wifi("  -54 dBm  2412 MHz  WPA2  Home Net 5G\n  -80 dBm  5180 MHz  open  cafe\ngarbage\n");
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].ssid.as_str(), "Home Net 5G");
        assert_eq!(w[1].detail.as_str(), "-80 dBm · 5180 · open");
        let b = parse_bt("Scanning for 10 s...\nAA:BB:CC:DD:EE:FF  Keyboard K380\n");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].name.as_str(), "Keyboard K380");
        let p = parse_apk("fastfetch-2.64.2-r0 - Like neofetch, but much faster\nhtop-3.4.1-r0 - Interactive process viewer\n");
        assert_eq!(p[0].name.as_str(), "fastfetch");
        assert_eq!(p[1].desc.as_str(), "Interactive process viewer");
    }
}
