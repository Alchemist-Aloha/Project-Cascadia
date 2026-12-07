// The panel as a TUI: the same pages, helpers and readings as the Slint panel
// (sys.rs is its), drawn by ratatui on whatever backend main.rs picked.
// Every button is a key and a clickable span: draw() records where each one
// landed, click() looks it up.
use crate::matrix::{self, Msg, MxEvent, Session};
use crate::sys::*;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Gauge, Paragraph};
use ratatui::Frame;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "reader.rs"]
mod reader;
use reader::{Reader, ReaderAction};

const TERM_LINES: usize = 500;
const PAGES: [&str; 12] = ["Home", "WiFi", "BT", "iOS", "Pkgs", "Sys", "Term", "Kern", "Sens", "Set", "Chat", "RSS"];
pub(crate) const PAGE_COUNT: usize = PAGES.len();
const TITLES: [&str; PAGES.len()] = ["Home", "Wi-Fi", "Bluetooth", "iOS", "Packages", "System", "Terminal", "Kernel", "Sensors", "Settings", "Matrix", "Miniflux"];
const CHAT: usize = 10;
const RSS: usize = 11;
const ROOM_MSGS: usize = 1000;
const SENSOR_MS: [u64; 6] = [100, 250, 500, 1000, 2000, 5000];

/// A colour scheme: the Slint panel's Material roles.
pub struct Theme {
    pub name: &'static str,
    pub bg: Color,
    pub surface: Color,
    pub primary: Color,
    pub on_primary: Color,
    pub text: Color,
    pub muted: Color,
    pub warn: Color,
}

const fn rgb(x: u32) -> Color {
    Color::Rgb((x >> 16) as u8, (x >> 8) as u8, x as u8)
}

const fn theme(name: &'static str, c: [u32; 7]) -> Theme {
    Theme { name, bg: rgb(c[0]), surface: rgb(c[1]), primary: rgb(c[2]), on_primary: rgb(c[3]), text: rgb(c[4]), muted: rgb(c[5]), warn: rgb(c[6]) }
}

pub const THEMES: [Theme; 6] = [
    theme("Cascadia dark", [0x141218, 0x24212a, 0xd0bcff, 0x381e72, 0xe6e1e5, 0x938f99, 0xffb4ab]),
    theme("Cascadia light", [0xfffbfe, 0xe7e0ec, 0x6750a4, 0xffffff, 0x1c1b1f, 0x625b71, 0xb3261e]),
    theme("Solarized dark", [0x002b36, 0x073642, 0x268bd2, 0xfdf6e3, 0xeee8d5, 0x839496, 0xdc322f]),
    theme("Amber", [0x120c00, 0x2a1c00, 0xffb000, 0x120c00, 0xffcc66, 0xb07a00, 0xff5f40]),
    theme("Green phosphor", [0x001100, 0x002a00, 0x33ff66, 0x001100, 0xa0ffa0, 0x3a8a3a, 0xffd000]),
    theme("High contrast", [0x000000, 0x303030, 0xffff00, 0x000000, 0xffffff, 0xc0c0c0, 0xff6060]),
];

/// The scheme in force (Settings', one for the whole program).
static THEME: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn th() -> &'static Theme {
    &THEMES[THEME.load(Relaxed) % THEMES.len()]
}

pub const FONT_PX: [u32; 9] = [12, 14, 16, 18, 20, 24, 28, 32, 40];
pub const ROTATIONS: [&str; 4] = ["Portrait", "Landscape, Home right", "Portrait upside down", "Landscape, Home left"];

/// What Settings sets; /etc/cascadia/tui.conf keeps it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Settings {
    pub px: u32,
    pub theme: usize,
    pub rotation: u8, // quarter turns clockwise
}

impl Settings {
    pub fn parse(s: &str) -> Settings {
        let mut v = Settings { px: 18, theme: 0, rotation: 0 };
        for l in s.lines() {
            match l.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
                Some(("font", x)) => v.px = x.parse().ok().filter(|p| FONT_PX.contains(p)).unwrap_or(v.px),
                Some(("theme", x)) => v.theme = THEMES.iter().position(|t| t.name == x).unwrap_or(v.theme),
                Some(("rotation", x)) => v.rotation = x.parse::<u8>().ok().filter(|r| *r < 4).unwrap_or(v.rotation),
                _ => {}
            }
        }
        v
    }

    pub fn text(&self) -> String {
        format!("font={}\ntheme={}\nrotation={}\n", self.px, THEMES[self.theme].name, self.rotation)
    }
}

pub enum Ev {
    Key(KeyEvent),
    Click(u16, u16),
    /// rows: up is negative
    Scroll(i32),
}

#[derive(Clone)]
enum Act {
    Page(usize),
    Run(String),
    Helper(&'static str, &'static str, Vec<String>),
    Input(Input),
    Select(usize),
    Stop,
    Clear,
    Bright(f32),
    UsbWake,
    PowerOff,
    Confirm(bool),
    WarnOnly,
    Rate(i32),
    Osk(Osk),
    /// the on-screen keyboard shown or hidden by hand
    Keyboard,
    /// Settings: the font a size step larger or smaller, a colour scheme, an orientation
    Font(i32),
    Theme(usize),
    Rotate(u8),
    /// Matrix: log in with the form's server, user and password; out; a
    /// room to show; the shown room's older messages
    MxLogin,
    MxLogout,
    MxRoom(usize),
    MxOlder,
    Reader(ReaderAction),
}

/// An on-screen key.
#[derive(Clone, Copy, PartialEq)]
enum Osk {
    Char(char, char), // plain, shifted
    Shift,
    Ctrl,
    Alt,
    Back,
    Space,
    Enter,
    Esc,
}

/// The on-screen keyboard's rows: keys and their widths in units (12 a row).
fn osk_rows() -> Vec<Vec<(Osk, u16)>> {
    let chars = |plain: &str, shifted: &str| -> Vec<(Osk, u16)> { plain.chars().zip(shifted.chars()).map(|(a, b)| (Osk::Char(a, b), 1)).collect() };
    let mut r3 = vec![(Osk::Shift, 1)];
    r3.extend(chars("zxcvbnm,./", "ZXCVBNM<>?"));
    r3.push((Osk::Back, 1));
    vec![
        chars("1234567890-=", "!@#$%^&*()_+"),
        chars("qwertyuiop[]", "QWERTYUIOP{}"),
        chars("asdfghjkl;'\\", "ASDFGHJKL:\"|"),
        r3,
        vec![(Osk::Ctrl, 2), (Osk::Alt, 2), (Osk::Esc, 1), (Osk::Char('`', '~'), 1), (Osk::Space, 4), (Osk::Enter, 2)],
    ]
}
const OSK_KEY_ROWS: u16 = 3;

#[derive(Clone, Copy, PartialEq)]
enum Input {
    WifiSsid,
    WifiPass,
    Pkg,
    Cmd,
    Filter,
    MxServer,
    MxUser,
    MxPass,
    RssServer,
    RssKey,
}

enum JobMsg {
    Line(String),
    Done(String, i32, String),
}

pub struct App {
    page: usize,
    pub quit: bool,
    pub dirty: bool,
    term: VecDeque<String>,
    scroll: usize, // the output's (Terminal) or the log's (Kernel) lines up from the end
    job: Option<(i32, String)>,
    tx: Sender<JobMsg>,
    rx: Receiver<JobMsg>,
    nets: Vec<(String, String)>,
    devs: Vec<(String, String)>,
    pkgs: Vec<(String, String)>,
    sel: [usize; PAGES.len()],
    input: Option<(Input, String)>,
    pkg: String,
    prev_cpu: Vec<(u64, u64)>,
    cpu: Vec<f32>,
    load: String,
    mem: (f32, String),
    temps: Vec<(String, String)>,
    power: String,
    uptime: String,
    ssh: Vec<(String, String)>,
    sysinfo: String,
    bright: (f32, f32),
    kmsg: Kmsg,
    warn_only: bool,
    sensors: Arc<Mutex<Groups>>,
    sensors_on: Arc<AtomicBool>,
    sensor_ms: Arc<AtomicU64>,
    confirm_off: bool,
    /// the on-screen keyboard under an input (--gpu: perhaps no keyboard at all)
    pub osk: bool,
    shift: bool,
    kbd_shown: bool,
    wifi_target: String, // the network a password is typed for
    kfilter: String,     // the kernel log's lines that contain it
    pub settings: Settings,
    /// the settings changed: main.rs hands them to the backend
    pub reconfigure: bool,
    conf: Option<std::path::PathBuf>,
    mx: Mx,
    reader: Reader,
    // the on-screen Ctrl and Alt: for the next key, as Shift
    ctrl: bool,
    alt: bool,
    time: (String, String),
    ticks: u32,
    hits: Vec<(Rect, Act)>,
    wake_tx: Sender<String>,
    wake_rx: Receiver<String>,
    wake_status: Option<(String, Instant)>,
}

impl App {
    /// `conf`: where the settings are kept (None: defaults, not kept).
    pub fn new(conf: Option<std::path::PathBuf>) -> App {
        // the settings and the Matrix account, one file; a matrix.conf of
        // before moved into it
        let mut text = conf.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        let old = conf.as_ref().map(|c| c.with_file_name("matrix.conf")).filter(|o| o.exists());
        if let Some(o) = &old {
            if Session::parse(&text).is_none() {
                text += &std::fs::read_to_string(o).unwrap_or_default();
            }
        }
        let settings = Settings::parse(&text);
        THEME.store(settings.theme, Relaxed);
        let (tx, rx) = channel();
        let (wake_tx, wake_rx) = channel();
        let sensors = Arc::new(Mutex::new(Groups::new()));
        let (on, ms) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(1000)));
        {
            // an IIO read waits for the chip's next sample: on a thread of its
            // own, the rates up while the page shows (as the panel does)
            let (sensors, on, ms) = (sensors.clone(), on.clone(), ms.clone());
            std::thread::spawn(move || {
                let sys = std::path::Path::new("/sys");
                let mut saved = Vec::new();
                loop {
                    if on.load(Relaxed) {
                        if saved.is_empty() {
                            saved = iio_rates_up(sys, 100.0);
                        }
                        *sensors.lock().unwrap() = sensor_groups(sys);
                    } else {
                        for (f, v) in saved.drain(..) {
                            let _ = std::fs::write(f, v);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(ms.load(Relaxed)));
                }
            });
        }
        let mut a = App {
            page: 0,
            quit: false,
            dirty: true,
            term: VecDeque::from(["Cascadia TUI. Helper output appears here.".to_string()]),
            scroll: 0,
            job: None,
            tx,
            rx,
            nets: vec![],
            devs: vec![],
            pkgs: vec![],
            sel: [0; PAGES.len()],
            input: None,
            pkg: String::new(),
            prev_cpu: cpu_times(&std::fs::read_to_string("/proc/stat").unwrap_or_default()),
            cpu: vec![],
            load: String::new(),
            mem: (0.0, String::new()),
            temps: vec![],
            power: String::new(),
            uptime: String::new(),
            ssh: vec![],
            sysinfo: String::new(),
            bright: (0.0, 0.0),
            kmsg: Kmsg { f: None, lines: VecDeque::new() },
            warn_only: false,
            sensors,
            sensors_on: on,
            sensor_ms: ms,
            confirm_off: false,
            osk: false,
            shift: false,
            kbd_shown: false,
            wifi_target: String::new(),
            kfilter: String::new(),
            settings,
            reconfigure: true,
            mx: Mx::new(&text),
            reader: Reader::new(&text),
            conf,
            ctrl: false,
            alt: false,
            time: local_time(),
            ticks: 0,
            hits: vec![],
            wake_tx,
            wake_rx,
            wake_status: None,
        };
        if let Some(o) = old {
            a.save_conf();
            let _ = std::fs::remove_file(o);
        }
        a.tick();
        a
    }

    /// New settings: in force at once (the backend's part at the next draw), kept.
    fn set(&mut self, s: Settings) {
        self.settings = s;
        THEME.store(s.theme, Relaxed);
        self.reconfigure = true;
        self.save_conf();
    }

    /// Settings and the Matrix and Miniflux credentials, in one private file.
    fn save_conf(&self) {
        if let Some(p) = &self.conf {
            let _ = write_durably(p, &(self.settings.text() + &self.mx.text() + &self.reader.text()));
        }
    }

    /// To page `p` (0-based), as its tab does.
    pub fn goto(&mut self, p: usize) {
        self.act(Act::Page(p.min(PAGES.len() - 1)));
    }

    /// Once a second: the clock and what the page shows.
    pub fn tick(&mut self) {
        self.time = local_time();
        if self.page == 0 && self.ticks % 2 == 0 {
            let now = cpu_times(&std::fs::read_to_string("/proc/stat").unwrap_or_default());
            self.cpu = cpu_usage(&self.prev_cpu, &now);
            self.prev_cpu = now;
            let up: f64 = read_trim("/proc/uptime").split(' ').next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
            self.load = read_trim("/proc/loadavg").splitn(4, ' ').take(3).collect::<Vec<_>>().join(" ");
            self.mem = mem_stats();
            self.temps = temps();
            self.power = power();
            self.uptime = format!("up {}", dur(up as u64));
            self.ssh = ssh_sessions(up);
        }
        if self.page == 7 && self.kmsg.drain() > 0 {
            self.dirty = true;
        }
        if self.ticks % 5 == 0 {
            self.sysinfo = sysinfo();
            if let (Some(m), Some(c)) = (read_num("max_brightness"), read_num("brightness")) {
                self.bright = (c, m);
            }
        }
        self.sensors_on.store(self.page == 8, Relaxed);
        if let Some((_, at)) = &self.wake_status {
            if at.elapsed() >= Duration::from_secs(4) {
                self.wake_status = None;
            }
        }
        self.ticks = self.ticks.wrapping_add(1);
        self.dirty = true;
    }

    /// What the job thread sent since.
    pub fn poll(&mut self) {
        while let Ok(msg) = self.wake_rx.try_recv() {
            self.push(&format!("[usb-wake] {msg}"));
            self.wake_status = Some((msg, Instant::now()));
            self.dirty = true;
        }
        while let Ok(e) = self.mx.rx.try_recv() {
            self.mx_event(e);
            self.dirty = true;
        }
        let (changed, save) = self.reader.poll();
        self.dirty |= changed;
        if save {
            self.save_conf();
            if self.page == RSS {
                self.reader.enter();
            }
        }
        while let Ok(m) = self.rx.try_recv() {
            match m {
                JobMsg::Line(l) => self.push(&l),
                JobMsg::Done(cmd, status, out) => {
                    self.push(&format!("[exit {status}]"));
                    self.job = None;
                    if cmd.starts_with("wifi 'scan'") {
                        self.nets = parse_wifi(&out);
                    } else if cmd.starts_with("bluetooth 'scan'") {
                        self.devs = parse_bt(&out);
                    } else if cmd.starts_with("apk 'search'") {
                        self.pkgs = parse_apk(&out);
                    }
                }
            }
            self.dirty = true;
        }
    }

    fn push(&mut self, l: &str) {
        self.term.push_back(strip_ansi(l));
        while self.term.len() > TERM_LINES {
            self.term.pop_front();
        }
    }

    /// One command at a time, its output streamed into the terminal.
    fn run(&mut self, cmd: String) {
        if self.job.is_some() {
            return;
        }
        self.push(&format!("$ {cmd}"));
        self.scroll = 0;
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
            Err(e) => return self.push(&format!("cannot run: {e}")),
        };
        self.job = Some((child.id() as i32, cmd.clone()));
        let out = child.stdout.take().unwrap();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut all = String::new();
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                all.push_str(&line);
                all.push('\n');
                let _ = tx.send(JobMsg::Line(line));
            }
            let status = child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
            let _ = tx.send(JobMsg::Done(cmd, status, all));
        });
    }

    fn act(&mut self, a: Act) {
        self.dirty = true;
        match a {
            Act::Page(p) => {
                self.page = p;
                self.scroll = 0;
                self.input = None;
                if p == RSS {
                    self.reader.enter();
                }
                // with the on-screen keyboard, the pages that are typed into
                // open with their field (and the keyboard)
                if self.osk {
                    match p {
                        4 => self.input = Some((Input::Pkg, self.pkg.clone())),
                        6 => self.input = Some((Input::Cmd, String::new())),
                        // (logged out: the form's first field still empty)
                        CHAT if self.mx.session.is_none() => {
                            self.input = [(Input::MxServer, &self.mx.server), (Input::MxUser, &self.mx.user), (Input::MxPass, &self.mx.pass)]
                                .into_iter()
                                .find(|f| f.1.is_empty())
                                .map(|f| (f.0, String::new()));
                        }
                        RSS if self.reader.can_setup() => {
                            let kind = if self.reader.server.is_empty() { Input::RssServer } else { Input::RssKey };
                            self.input = Some((kind, String::new()));
                        }
                        _ => {}
                    }
                }
                self.tick();
            }
            Act::Run(c) => self.run(c),
            Act::Helper(h, s, args) => match helper_cmd(h, s, &args) {
                Some(c) => self.run(c),
                None => self.push(&format!("not a helper: {h}")),
            },
            Act::Input(k) => {
                let init = match k {
                    Input::Pkg => self.pkg.clone(),
                    Input::Filter => self.kfilter.clone(),
                    Input::RssServer => self.reader.server.clone(),
                    _ => String::new(),
                };
                // a password for the selected network; none selected: its name first
                let k = match (k, self.selected().cloned()) {
                    (Input::WifiPass, Some((ssid, _))) => {
                        self.wifi_target = ssid;
                        k
                    }
                    (Input::WifiPass, None) => Input::WifiSsid,
                    _ => k,
                };
                self.input = Some((k, init));
            }
            Act::Select(i) => {
                self.sel[self.page] = i;
                // a search result is the package the buttons act on
                if self.page == 4 {
                    if let Some((name, _)) = self.pkgs.get(i).cloned() {
                        if let Some((Input::Pkg, t)) = &mut self.input {
                            *t = name.clone();
                        }
                        self.pkg = name;
                    }
                }
            }
            Act::Font(d) => {
                let i = FONT_PX.iter().position(|&p| p == self.settings.px).unwrap_or(3) as i32;
                let px = FONT_PX[(i + d).clamp(0, FONT_PX.len() as i32 - 1) as usize];
                self.set(Settings { px, ..self.settings });
            }
            Act::Theme(t) => self.set(Settings { theme: t % THEMES.len(), ..self.settings }),
            Act::Rotate(r) => self.set(Settings { rotation: r % 4, ..self.settings }),
            Act::MxLogin => {
                if self.mx.server.is_empty() || self.mx.user.is_empty() || self.mx.pass.is_empty() {
                    self.mx.status = "server, user and password first".into();
                    return;
                }
                self.mx.status = "logging in…".into();
                let (server, user, pass, tx) = (self.mx.server.clone(), self.mx.user.clone(), std::mem::take(&mut self.mx.pass), self.mx.tx.clone());
                std::thread::spawn(move || {
                    let _ = tx.send(match matrix::login(&server, &user, &pass) {
                        Ok(s) => MxEvent::LoggedIn(s),
                        Err(e) => MxEvent::Status(format!("login: {e}")),
                    });
                });
            }
            Act::MxLogout => {
                if let Some(s) = self.mx.session.take() {
                    matrix::logout(s);
                }
                self.mx.stop.store(true, Relaxed);
                self.mx.rooms.clear();
                self.mx.status = "logged out".into();
                self.save_conf();
            }
            Act::MxRoom(i) => {
                self.mx.room = i.min(self.mx.rooms.len().saturating_sub(1));
                self.mx.want_room = None;
                self.scroll = 0;
                self.save_conf();
            }
            Act::MxOlder => self.mx_older(),
            Act::Reader(ReaderAction::Connect) => {
                if self.reader.can_setup() {
                    match self.input.take() {
                        Some((kind @ (Input::RssServer | Input::RssKey), text)) => self.submit(kind, text),
                        _ => {
                            let kind = if self.reader.server.is_empty() { Input::RssServer } else { Input::RssKey };
                            self.act(Act::Input(kind));
                        }
                    }
                }
            }
            Act::Reader(action) => {
                if self.reader.act(action) {
                    self.save_conf();
                }
            }
            Act::Keyboard => {
                self.kbd_shown = !self.kbd_shown;
                if !self.kbd_shown {
                    self.input = None;
                }
            }
            Act::Stop => {
                if let Some((pid, _)) = self.job {
                    // the whole group: sh and whatever it started
                    unsafe { libc::kill(-pid, libc::SIGTERM) };
                }
            }
            Act::Clear => {
                self.term.clear();
                self.scroll = 0;
            }
            Act::Bright(d) => {
                let (c, m) = self.bright;
                let v = (c + d * m / 10.0).clamp(1.0, m).round();
                if std::fs::write(format!("{BL}brightness"), format!("{v}")).is_ok() {
                    self.bright.0 = v;
                }
            }
            Act::UsbWake => {
                self.wake_status = Some(("waking PC…".into(), Instant::now()));
                let tx = self.wake_tx.clone();
                std::thread::spawn(move || {
                    let msg = match usb_wake("/dev/hidg0") {
                        Ok(()) => "PC wake sent".into(),
                        Err(e) => format!("wake failed: {e}"),
                    };
                    let _ = tx.send(msg);
                });
            }
            Act::PowerOff => self.confirm_off = true,
            Act::Confirm(yes) => {
                self.confirm_off = false;
                if yes {
                    self.run("sync; poweroff".into());
                }
            }
            Act::WarnOnly => {
                self.warn_only = !self.warn_only;
                self.scroll = 0;
            }
            Act::Osk(k) => {
                let code = match k {
                    Osk::Shift => {
                        self.shift = !self.shift;
                        return;
                    }
                    Osk::Ctrl => {
                        self.ctrl = !self.ctrl;
                        return;
                    }
                    Osk::Alt => {
                        self.alt = !self.alt;
                        return;
                    }
                    Osk::Char(a, b) => KeyCode::Char(if std::mem::take(&mut self.shift) { b } else { a }),
                    Osk::Back => KeyCode::Backspace,
                    Osk::Space => KeyCode::Char(' '),
                    Osk::Enter => KeyCode::Enter,
                    Osk::Esc => KeyCode::Esc,
                };
                let mut m = KeyModifiers::NONE;
                if std::mem::take(&mut self.ctrl) {
                    m |= KeyModifiers::CONTROL;
                }
                if std::mem::take(&mut self.alt) {
                    m |= KeyModifiers::ALT;
                }
                self.key(KeyEvent::new(code, m));
            }
            Act::Rate(d) => {
                let cur = self.sensor_ms.load(Relaxed);
                let i = SENSOR_MS.iter().position(|&x| x == cur).unwrap_or(3) as i32;
                self.sensor_ms.store(SENSOR_MS[(i + d).clamp(0, 5) as usize], Relaxed);
            }
        }
    }

    /// The list of the page, and the action for its selected row.
    fn list(&self) -> Option<&Vec<(String, String)>> {
        match self.page {
            1 => Some(&self.nets),
            2 => Some(&self.devs),
            4 => Some(&self.pkgs),
            _ => None,
        }
    }

    fn selected(&self) -> Option<&(String, String)> {
        self.list()?.get(self.sel[self.page])
    }

    /// The page's buttons: (key, label, action), the first one Enter's too.
    fn buttons(&self) -> Vec<(char, &'static str, Act)> {
        let tgt = self.selected().map(|x| x.0.clone());
        let on = |v: &Option<String>| v.iter().cloned().collect::<Vec<_>>();
        let mut b = match self.page {
            0 => vec![('w', "Wake PC", Act::UsbWake)],
            1 => vec![
                ('\n', "Connect", Act::Input(Input::WifiPass)),
                ('o', "Other network…", Act::Input(Input::WifiSsid)),
                ('s', "Scan", Act::Helper("wifi", "scan", vec![])),
                ('t', "Status", Act::Run("wifi".into())),
                ('j', "Join remembered", Act::Helper("wifi", "up", vec![])),
                ('d', "Disconnect", Act::Helper("wifi", "down", vec![])),
                ('f', "Forget", Act::Helper("wifi", "forget", on(&tgt))),
                ('a', "Auto on", Act::Helper("wifi", "auto", vec!["on".into()])),
                ('A', "Auto off", Act::Helper("wifi", "auto", vec!["off".into()])),
            ],
            2 => vec![
                ('\n', "Pair", Act::Helper("bluetooth", "pair", on(&tgt))),
                ('s', "Scan", Act::Helper("bluetooth", "scan", vec![])),
                ('t', "Status", Act::Run("bluetooth".into())),
                ('o', "On", Act::Helper("bluetooth", "on", vec![])),
                ('O', "Off", Act::Helper("bluetooth", "off", vec![])),
                ('c', "Connect", Act::Helper("bluetooth", "connect", on(&tgt))),
                ('d', "Disconnect", Act::Helper("bluetooth", "disconnect", on(&tgt))),
                ('f', "Forget", Act::Helper("bluetooth", "forget", on(&tgt))),
                ('b', "Start at boot", Act::Helper("bluetooth", "auto", vec!["on".into()])),
                ('B', "Not at boot", Act::Helper("bluetooth", "auto", vec!["off".into()])),
            ],
            3 => vec![
                ('m', "Mount System", Act::Helper("ios", "mount", vec![])),
                ('u', "Unmount", Act::Helper("ios", "umount", vec![])),
                ('p', "Partitions", Act::Helper("ios", "parts", vec![])),
                ('t', "Status", Act::Run("ios".into())),
                ('s', "Catch up (scan)", Act::Helper("ios", "scan", vec![])),
                ('l', "List /mnt/ios", Act::Run("ls -la /mnt/ios".into())),
            ],
            4 => {
                let p = vec![self.pkg.clone()];
                vec![
                    ('/', "Name", Act::Input(Input::Pkg)),
                    ('s', "Search", Act::Helper("apk", "search", vec!["-v".into(), self.pkg.clone()])),
                    ('i', "Install", Act::Helper("apk", "add", p.clone())),
                    ('r', "Remove", Act::Helper("apk", "del", p)),
                    ('u', "Update index", Act::Helper("apk", "update", vec![])),
                    ('U', "Upgrade all", Act::Helper("apk", "upgrade", vec![])),
                    ('l', "Installed", Act::Run("apk info | sort".into())),
                ]
            }
            5 => vec![
                ('+', "Brighter", Act::Bright(1.0)),
                ('-', "Dimmer", Act::Bright(-1.0)),
                ('d', "Details", Act::Run("uptime; free -m; df -h /; ip -br addr".into())),
                ('k', "Kernel log", Act::Run("dmesg | tail -40".into())),
                ('w', "Wake PC", Act::UsbWake),
                ('P', "Power off…", Act::PowerOff),
            ],
            6 => vec![(':', "Command", Act::Input(Input::Cmd)), ('c', "Clear", Act::Clear)],
            7 => vec![
                ('w', if self.warn_only { "All messages" } else { "Warnings only" }, Act::WarnOnly),
                ('/', "Filter", Act::Input(Input::Filter)),
            ],
            8 => vec![('<', "Faster", Act::Rate(-1)), ('>', "Slower", Act::Rate(1))],
            CHAT if self.mx.session.is_none() => vec![
                ('\n', "Log in", Act::MxLogin),
                ('s', "Server", Act::Input(Input::MxServer)),
                ('u', "User", Act::Input(Input::MxUser)),
                ('p', "Password", Act::Input(Input::MxPass)),
            ],
            CHAT => {
                let n = self.mx.rooms.len().max(1);
                vec![
                    ('n', "Next room", Act::MxRoom((self.mx.room + 1) % n)),
                    ('p', "Previous room", Act::MxRoom((self.mx.room + n - 1) % n)),
                    ('o', "Older", Act::MxOlder),
                    ('L', "Log out", Act::MxLogout),
                ]
            }
            9 => {
                let mut b = vec![('c', "Next colours", Act::Theme(self.settings.theme + 1))];
                if self.osk {
                    b.insert(0, ('-', "Smaller", Act::Font(-1)));
                    b.insert(1, ('+', "Larger", Act::Font(1)));
                    b.push(('o', "Rotate", Act::Rotate(self.settings.rotation + 1)));
                }
                b
            }
            RSS => self.reader.buttons(),
            _ => vec![],
        };
        if self.job.is_some() {
            b.insert(0, ('x', "Stop", Act::Stop));
        }
        b
    }

    pub fn event(&mut self, ev: Ev) {
        self.dirty = true;
        match ev {
            Ev::Click(x, y) => {
                let hit = self.hits.iter().rev().find(|(r, _)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height);
                if let Some((_, a)) = hit.cloned() {
                    self.act(a);
                }
            }
            Ev::Scroll(d) => self.scroll_by(d),
            Ev::Key(k) => self.key(k),
        }
    }

    fn scroll_by(&mut self, d: i32) {
        if self.page == RSS {
            self.reader.scroll(d);
        } else if let Some(l) = self.list() {
            let n = l.len();
            let s = &mut self.sel[self.page];
            *s = (*s as i32 + d).clamp(0, n.saturating_sub(1) as i32) as usize;
        } else {
            self.scroll = (self.scroll as i32 - d).max(0) as usize;
            // (the chat scrolled past its top: the older messages fetched)
            if self.page == CHAT && self.scroll >= self.mx.top {
                self.scroll = self.mx.top;
                self.mx_older();
            }
        }
    }

    fn key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        // Ctrl-C: the job stopped, else the input dropped, else the end
        if ctrl && k.code == KeyCode::Char('c') {
            if self.job.is_some() {
                self.act(Act::Stop);
            } else if self.input.take().is_none() {
                self.quit = true;
            }
            return;
        }
        if self.confirm_off {
            match k.code {
                KeyCode::Char('y') | KeyCode::Enter => self.act(Act::Confirm(true)),
                _ => self.act(Act::Confirm(false)),
            }
            return;
        }
        if let Some((kind, mut text)) = self.input.take() {
            match k.code {
                KeyCode::Esc => return,
                KeyCode::Enter => return self.submit(kind, text),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if ctrl => text.clear(),
                KeyCode::Char(c) if !ctrl && !k.modifiers.contains(KeyModifiers::ALT) => text.push(c),
                _ => {}
            }
            // (live: the buttons act on what is typed so far, the log filters as it is typed)
            match kind {
                Input::Pkg => self.pkg = text.trim().to_string(),
                Input::Filter => {
                    self.kfilter = text.clone();
                    self.scroll = 0;
                }
                _ => {}
            }
            self.input = Some((kind, text));
            return;
        }
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char(c @ '1'..='9') => self.act(Act::Page(c as usize - '1' as usize)),
            KeyCode::Char('0') => self.act(Act::Page(9)),
            KeyCode::Char('M') => self.act(Act::Page(CHAT)),
            KeyCode::Char('R') => self.act(Act::Page(RSS)),
            KeyCode::Esc if self.page == RSS => self.act(Act::Reader(ReaderAction::Back)),
            KeyCode::Right | KeyCode::Tab => self.act(Act::Page((self.page + 1) % PAGES.len())),
            KeyCode::Left | KeyCode::BackTab => self.act(Act::Page((self.page + PAGES.len() - 1) % PAGES.len())),
            KeyCode::Up => self.scroll_by(-1),
            KeyCode::Down => self.scroll_by(1),
            KeyCode::PageUp => self.scroll_by(-10),
            KeyCode::PageDown => self.scroll_by(10),
            KeyCode::End => self.scroll = 0,
            KeyCode::Enter => {
                if let Some((_, _, a)) = self.buttons().into_iter().find(|b| b.0 == '\n') {
                    self.act(a);
                }
            }
            KeyCode::Char(c) => {
                if let Some((_, _, a)) = self.buttons().into_iter().find(|b| b.0 == c) {
                    self.act(a);
                }
            }
            _ => {}
        }
    }

    fn submit(&mut self, kind: Input, text: String) {
        match kind {
            Input::Cmd if !text.trim().is_empty() => self.run(text),
            Input::Pkg => {
                self.pkg = text.trim().to_string();
                if !self.pkg.is_empty() {
                    let a = Act::Helper("apk", "search", vec!["-v".into(), self.pkg.clone()]);
                    self.act(a);
                }
            }
            Input::WifiSsid if !text.trim().is_empty() => {
                self.wifi_target = text.trim().to_string();
                self.input = Some((Input::WifiPass, String::new()));
            }
            // the form's fields one after the other, the password's Enter the login
            Input::MxServer => {
                self.mx.server = text.trim().to_string();
                self.save_conf();
                self.input = self.mx.user.is_empty().then(|| (Input::MxUser, String::new()));
            }
            Input::MxUser => {
                self.mx.user = text.trim().to_string();
                self.save_conf();
                self.input = Some((Input::MxPass, String::new()));
            }
            Input::MxPass => {
                self.mx.pass = text;
                self.act(Act::MxLogin);
            }
            Input::RssServer if self.reader.can_setup() => {
                if self.reader.set_server(&text) {
                    self.save_conf();
                    self.input = Some((Input::RssKey, String::new()));
                }
            }
            Input::RssKey => self.reader.connect(&text),
            Input::WifiPass if !self.wifi_target.is_empty() => {
                // no password: an open network
                let ssid = self.wifi_target.clone();
                let args = if text.is_empty() { vec![ssid] } else { vec![ssid, text] };
                self.act(Act::Helper("wifi", "connect", args));
            }
            _ => {}
        }
    }

    // ---- drawing ----

    pub fn draw(&mut self, f: &mut Frame) {
        self.hits.clear();
        let area = f.area();
        f.render_widget(Block::new().style(Style::new().bg(th().bg).fg(th().text)), area);
        let kbd = if self.osk && (self.input.is_some() || self.kbd_shown) { osk_rows().len() as u16 * OSK_KEY_ROWS } else { 0 };
        let [head, tabs, body, bar, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(self.tab_rows(area.width)),
            Constraint::Min(1),
            Constraint::Length(self.bar_rows(area.width) + 1),
            Constraint::Length(kbd),
        ])
        .areas(area);
        self.draw_head(f, head);
        self.draw_tabs(f, tabs);
        // the helpers' output under the pages that run them
        let (page, out) = if (1..=5).contains(&self.page) {
            let [p, o] = Layout::vertical([Constraint::Min(6), Constraint::Percentage(35)]).areas(body);
            (p, Some(o))
        } else {
            (body, None)
        };
        match self.page {
            0 => self.draw_home(f, page),
            1 => self.draw_list(f, page, "Networks (s: scan)", |(s, d)| vec![Span::raw(s.clone()), Span::styled(format!("  {d}"), Style::new().fg(th().muted))]),
            2 => self.draw_list(f, page, "Devices (s: scan)", |(a, n)| vec![Span::raw(n.clone()), Span::styled(format!("  {a}"), Style::new().fg(th().muted))]),
            3 => self.draw_text(f, page, "iOS", "The iOS System volume, read-only at /mnt/ios. Catch up scans the NAND for what iOS wrote since."),
            4 => {
                let [n, l] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(page);
                let name = if self.pkg.is_empty() { "(/ to type a name)".to_string() } else { self.pkg.clone() };
                f.render_widget(Paragraph::new(Line::from(vec![Span::styled(" Package: ", Style::new().fg(th().muted)), Span::raw(name)])), n);
                self.draw_list(f, l, "Search results", |(n, d)| vec![Span::raw(n.clone()), Span::styled(format!("  {d}"), Style::new().fg(th().muted))]);
            }
            5 => self.draw_system(f, page),
            6 => self.draw_output(f, page, "Terminal"),
            7 => self.draw_kernel(f, page),
            8 => self.draw_sensors(f, page),
            9 => self.draw_settings(f, page),
            CHAT => self.draw_chat(f, page),
            RSS => self.reader.draw(f, page, &mut self.hits),
            _ => unreachable!(),
        }
        if let Some(o) = out {
            self.draw_output(f, o, "Output");
        }
        self.draw_bar(f, bar);
        if kbd > 0 {
            self.draw_osk(f, keys);
        }
        if self.confirm_off {
            self.draw_confirm(f, area);
        }
    }

    fn draw_head(&mut self, f: &mut Frame, r: Rect) {
        let l = Line::from(vec![
            Span::styled(" Cascadia ", Style::new().fg(th().on_primary).bg(th().primary).add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {}", TITLES[self.page]), Style::new().add_modifier(Modifier::BOLD)),
        ]);
        let x = r.x + l.width() as u16 + 1;
        f.render_widget(Paragraph::new(l).style(Style::new().bg(th().surface)), r);
        if self.osk {
            let on = self.kbd_shown || self.input.is_some();
            let st = if on { Style::new().fg(th().on_primary).bg(th().primary) } else { Style::new().fg(th().text).bg(th().bg) };
            let k = Rect::new(x, r.y, 3, 1).intersection(r);
            f.render_widget(Paragraph::new(Span::styled(" ⌨ ", st)), k);
            self.hits.push((k, Act::Keyboard));
        }
        // the time and date where they fit beside the title (and ⌨): the date
        // goes first, then the time
        let used = x - r.x + if self.osk { 4 } else { 0 };
        let right = [format!("{}  {} ", self.time.0, self.time.1), format!("{} ", self.time.0)]
            .into_iter()
            .find(|t| t.chars().count() as u16 + used <= r.width);
        if let Some(right) = right {
            f.render_widget(Paragraph::new(Span::styled(right, Style::new().fg(th().primary))).right_aligned(), r);
        }
    }

    fn tab(i: usize) -> String {
        let key = match i {
            CHAT => 'M',
            RSS => 'R',
            _ => char::from(b'0' + ((i + 1) % 10) as u8),
        };
        format!(" {key} {} ", PAGES[i])
    }

    /// The rows the tabs wrap onto at this width (two in a narrow portrait).
    fn tab_rows(&self, width: u16) -> u16 {
        let (mut rows, mut x) = (1, 0);
        for i in 0..PAGES.len() {
            let w = Self::tab(i).chars().count() as u16;
            if x + w > width && x > 0 {
                (rows, x) = (rows + 1, 0);
            }
            x += w;
        }
        rows
    }

    fn draw_tabs(&mut self, f: &mut Frame, r: Rect) {
        let mut rows: Vec<Vec<Span>> = vec![vec![]];
        let (mut x, mut y) = (r.x, r.y);
        for i in 0..PAGES.len() {
            let s = Self::tab(i);
            let w = s.chars().count() as u16;
            if x + w > r.x + r.width && x > r.x {
                rows.push(vec![]);
                (x, y) = (r.x, y + 1);
            }
            let st = if i == self.page { Style::new().fg(th().on_primary).bg(th().primary) } else { Style::new().fg(th().muted) };
            self.hits.push((Rect::new(x, y, w, 1), Act::Page(i)));
            rows.last_mut().unwrap().push(Span::styled(s, st));
            x += w;
        }
        f.render_widget(Paragraph::new(rows.into_iter().map(Line::from).collect::<Vec<_>>()), r);
    }

    /// The rows the buttons wrap onto at this width.
    fn bar_rows(&self, width: u16) -> u16 {
        let (mut rows, mut x) = (1, 0);
        for (_, label, _) in self.buttons() {
            let w = label.chars().count() as u16 + 4;
            if x + w > width && x > 0 {
                (rows, x) = (rows + 1, 0);
            }
            x += w + 1;
        }
        rows
    }

    /// The buttons, wrapped, then what runs (or the input).
    fn draw_bar(&mut self, f: &mut Frame, r: Rect) {
        let mut rows: Vec<Vec<Span>> = vec![vec![]];
        let (mut x, mut y) = (r.x, r.y);
        for (k, label, a) in self.buttons() {
            let key = if k == '\n' { "⏎".to_string() } else { k.to_string() };
            let s = format!(" {key} {label} ");
            let w = s.chars().count() as u16;
            if x + w > r.x + r.width && x > r.x {
                rows.push(vec![]);
                (x, y) = (r.x, y + 1);
            }
            if y >= r.y + r.height {
                break;
            }
            self.hits.push((Rect::new(x, y, w, 1), a));
            let st = if k == '\n' || k == 'x' { Style::new().fg(th().on_primary).bg(th().primary) } else { Style::new().bg(th().surface) };
            rows.last_mut().unwrap().push(Span::styled(s, st));
            rows.last_mut().unwrap().push(Span::raw(" "));
            x += w + 1;
        }
        let status = if let Some((k, t)) = &self.input {
            let what = match k {
                Input::WifiSsid => "network name".into(),
                Input::WifiPass => format!("password for {} (empty: open)", self.wifi_target),
                Input::Pkg => "package".into(),
                Input::Cmd => "command".into(),
                Input::Filter => "lines containing".into(),
                Input::MxServer => "Matrix server (e.g. matrix.org)".into(),
                Input::MxUser => "user name".into(),
                Input::MxPass => "password".into(),
                Input::RssServer => "Miniflux server URL".into(),
                Input::RssKey => "Miniflux API key".into(),
            };
            let shown = if matches!(k, Input::WifiPass | Input::MxPass | Input::RssKey) { "•".repeat(t.chars().count()) } else { t.clone() };
            let line = format!(" {what}: {shown}");
            let cx = r.x + line.chars().count() as u16;
            f.set_cursor_position((cx.min(r.x + r.width - 1), r.y + r.height - 1));
            Line::from(Span::styled(line, Style::new().fg(th().primary)))
        } else if let Some((_, cmd)) = &self.job {
            Line::from(Span::styled(format!(" running: {cmd}"), Style::new().fg(th().primary)))
        } else if let Some((msg, _)) = &self.wake_status {
            Line::from(Span::styled(format!(" {msg}"), Style::new().fg(th().primary)))
        } else {
            Line::from(Span::styled(" 1-9 ←→ pages · ↑↓ select · ⏎ first button · q quit", Style::new().fg(th().muted)))
        };
        let mut lines: Vec<Line> = rows.into_iter().map(Line::from).collect();
        // the status takes the last row
        lines.truncate(r.height as usize - 1);
        while lines.len() < r.height as usize - 1 {
            lines.push(Line::default());
        }
        lines.push(status);
        f.render_widget(Paragraph::new(lines), r);
    }

    fn card<'a>(title: &'a str) -> Block<'a> {
        Block::new().borders(Borders::ALL).border_style(Style::new().fg(th().muted)).title(Span::styled(format!(" {title} "), Style::new().fg(th().primary)))
    }

    fn draw_home(&mut self, f: &mut Frame, r: Rect) {
        // the pixel clock where it fits, else the time as text
        let big = big_text(&self.time.0);
        // (its card 13 rows, the gauges' 8, the cards under them 4 at least)
        let fits = big[0].chars().count() as u16 + 2 <= r.width && r.height >= 13 + 8 + 4;
        let [clock, gauges, rest] =
            Layout::vertical([Constraint::Length(if fits { 13 } else { 5 }), Constraint::Length(8), Constraint::Min(4)]).areas(r);
        let b = Self::card("This iPad");
        let inner = b.inner(clock);
        f.render_widget(b, clock);
        let mut lines = vec![];
        if fits {
            lines.push(Line::default());
            lines.extend(big.into_iter().map(|l| Line::from(Span::styled(l, Style::new().fg(th().primary))).centered()));
            lines.push(Line::default());
        } else {
            lines.push(Line::from(Span::styled(self.time.0.clone(), Style::new().fg(th().primary).add_modifier(Modifier::BOLD))).centered());
        }
        lines.push(Line::from(self.time.1.clone()).centered());
        lines.push(Line::from(Span::styled(format!("{} · {}", self.power, self.uptime), Style::new().fg(th().muted))).centered());
        f.render_widget(Paragraph::new(lines), inner);
        let [c, m] = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(gauges);
        let cores: Vec<String> = self.cpu.iter().skip(1).enumerate().map(|(i, x)| format!("core {i} {:>3.0}%", x * 100.0)).collect();
        self.gauge(f, c, "CPU", self.cpu.first().copied().unwrap_or(0.0), &format!("{}\nload {}", cores.join(" · "), self.load));
        let (mv, md) = self.mem.clone();
        self.gauge(f, m, "Memory", mv, &md);
        let [t, s] = Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(rest);
        let b = Self::card("Temperatures");
        let inner = b.inner(t);
        f.render_widget(b, t);
        f.render_widget(Paragraph::new(kv_lines(&self.temps)), inner);
        let b = Self::card("SSH sessions");
        let inner = b.inner(s);
        f.render_widget(b, s);
        let ssh = if self.ssh.is_empty() { vec![Line::from(Span::styled("none", Style::new().fg(th().muted)))] } else { kv_lines(&self.ssh) };
        f.render_widget(Paragraph::new(ssh).wrap(ratatui::widgets::Wrap { trim: true }), inner);
    }

    fn gauge(&self, f: &mut Frame, r: Rect, title: &str, v: f32, detail: &str) {
        let b = Self::card(title);
        let inner = b.inner(r);
        f.render_widget(b, r);
        let [g, d] = Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(inner);
        f.render_widget(
            Gauge::default().ratio(v.clamp(0.0, 1.0) as f64).label(format!("{:.0}%", v * 100.0)).gauge_style(Style::new().fg(th().primary).bg(th().surface)),
            g,
        );
        f.render_widget(Paragraph::new(detail.to_string()).style(Style::new().fg(th().muted)), d);
    }

    /// A selectable list: its rows clickable, the selection kept in view.
    fn draw_list(&mut self, f: &mut Frame, r: Rect, title: &str, row: impl Fn(&(String, String)) -> Vec<Span<'static>>) {
        let b = Self::card(title);
        let inner = b.inner(r);
        f.render_widget(b, r);
        let items = self.list().cloned().unwrap_or_default();
        if items.is_empty() {
            f.render_widget(Paragraph::new(Span::styled("nothing yet", Style::new().fg(th().muted))), inner);
            return;
        }
        let h = inner.height as usize;
        let sel = self.sel[self.page].min(items.len() - 1);
        let first = sel.saturating_sub(h.saturating_sub(1));
        let mut lines = vec![];
        for (i, it) in items.iter().enumerate().skip(first).take(h) {
            let y = inner.y + (i - first) as u16;
            self.hits.push((Rect::new(inner.x, y, inner.width, 1), Act::Select(i)));
            let mut l = Line::from(row(it));
            if i == sel {
                l = l.style(Style::new().bg(th().surface).add_modifier(Modifier::BOLD));
                l.spans.insert(0, Span::styled("▶ ", Style::new().fg(th().primary)));
            } else {
                l.spans.insert(0, Span::raw("  "));
            }
            lines.push(l);
        }
        f.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_text(&self, f: &mut Frame, r: Rect, title: &str, text: &str) {
        let b = Self::card(title);
        let inner = b.inner(r);
        f.render_widget(b, r);
        f.render_widget(Paragraph::new(text.to_string()).wrap(ratatui::widgets::Wrap { trim: true }), inner);
    }

    fn draw_system(&mut self, f: &mut Frame, r: Rect) {
        let [br, info] = Layout::vertical([Constraint::Length(4), Constraint::Min(3)]).areas(r);
        let (c, m) = self.bright;
        let b = Self::card("Brightness (+ -)");
        let inner = b.inner(br);
        f.render_widget(b, br);
        let ratio = if m > 0.0 { (c / m) as f64 } else { 0.0 };
        f.render_widget(Gauge::default().ratio(ratio.clamp(0.0, 1.0)).label(format!("{c:.0} / {m:.0}")).gauge_style(Style::new().fg(th().primary).bg(th().surface)), inner);
        self.draw_text(f, info, "This iPad", &format!("{}\n\nPower off shuts Linux down. Press and hold Power to start the iPad again: it comes up in iOS.", self.sysinfo));
    }

    /// The last lines that fit, `scroll` up from the end.
    fn tail(lines: &[&str], h: usize, scroll: usize) -> Vec<Line<'static>> {
        let end = lines.len().saturating_sub(scroll);
        lines[end.saturating_sub(h)..end].iter().map(|l| Line::from(l.to_string())).collect()
    }

    fn draw_output(&mut self, f: &mut Frame, r: Rect, title: &str) {
        let b = Self::card(title);
        let inner = b.inner(r);
        f.render_widget(b, r);
        let v: Vec<&str> = self.term.iter().map(|s| s.as_str()).collect();
        self.scroll = self.scroll.min(v.len().saturating_sub(1));
        f.render_widget(Paragraph::new(Self::tail(&v, inner.height as usize, self.scroll)), inner);
    }

    fn draw_kernel(&mut self, f: &mut Frame, r: Rect) {
        let mut title = if self.warn_only { "dmesg: warnings and worse".to_string() } else { "dmesg".to_string() };
        if !self.kfilter.is_empty() {
            title += &format!(" containing \"{}\"", self.kfilter);
        }
        let b = Self::card(&title);
        let inner = b.inner(r);
        f.render_widget(b, r);
        let needle = self.kfilter.to_lowercase();
        let (warn, v): (Vec<bool>, Vec<&str>) = self
            .kmsg
            .lines
            .iter()
            .filter(|l| (!self.warn_only || l.0 <= 4) && (needle.is_empty() || l.1.to_lowercase().contains(&needle)))
            .map(|l| (l.0 <= 4, l.1.as_str()))
            .unzip();
        self.scroll = self.scroll.min(v.len().saturating_sub(1));
        let end = v.len().saturating_sub(self.scroll);
        let start = end.saturating_sub(inner.height as usize);
        let lines: Vec<Line> = (start..end)
            .map(|i| Line::from(Span::styled(v[i].to_string(), if warn[i] { Style::new().fg(th().warn) } else { Style::new() })))
            .collect();
        f.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_sensors(&mut self, f: &mut Frame, r: Rect) {
        let g = self.sensors.lock().unwrap().clone();
        let [head, cols] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(r);
        f.render_widget(Paragraph::new(Span::styled(format!(" refresh every {} ms (< >)", self.sensor_ms.load(Relaxed)), Style::new().fg(th().muted))), head);
        if g.is_empty() {
            f.render_widget(Paragraph::new(" Reading the sensors…"), cols);
            return;
        }
        let (l, rt) = split_columns(g);
        let [a, b] = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(cols);
        for (col, area) in [(l, a), (rt, b)] {
            let mut y = area.y;
            for (title, rows) in col {
                let h = (rows.len() as u16 + 2).min((area.y + area.height).saturating_sub(y));
                if h < 3 {
                    break;
                }
                let r = Rect::new(area.x, y, area.width, h);
                let bl = Self::card(&title);
                let inner = bl.inner(r);
                f.render_widget(bl, r);
                f.render_widget(Paragraph::new(kv_lines(&rows)), inner);
                y += h;
            }
        }
    }

    /// The keys, each a tile three rows tall, the rows centred.
    fn draw_osk(&mut self, f: &mut Frame, r: Rect) {
        let unit = (r.width + 1) / 12; // a key's columns and the gap after it
        for (i, row) in osk_rows().into_iter().enumerate() {
            let units: u16 = row.iter().map(|k| k.1).sum();
            let mut x = r.x + (r.width - (units * unit - 1)) / 2;
            let y = r.y + i as u16 * OSK_KEY_ROWS;
            for (k, n) in row {
                let w = n * unit - 1;
                let label = match k {
                    Osk::Char(a, b) => (if self.shift { b } else { a }).to_string(),
                    Osk::Shift => "⇧".into(),
                    Osk::Ctrl => "ctrl".into(),
                    Osk::Alt => "alt".into(),
                    Osk::Back => "⌫".into(),
                    Osk::Space => "space".into(),
                    Osk::Enter => "⏎".into(),
                    Osk::Esc => "esc".into(),
                };
                let lit = (k == Osk::Shift && self.shift) || (k == Osk::Ctrl && self.ctrl) || (k == Osk::Alt && self.alt) || k == Osk::Enter;
                let st = if lit { Style::new().fg(th().on_primary).bg(th().primary) } else { Style::new().fg(th().text).bg(th().surface) };
                let tile = Rect::new(x, y, w, OSK_KEY_ROWS - 1);
                f.render_widget(Paragraph::new(vec![Line::default(), Line::from(label).centered()]).style(st), tile.intersection(r));
                self.hits.push((Rect::new(x, y, w + 1, OSK_KEY_ROWS), Act::Osk(k)));
                x += w + 1;
            }
        }
    }

    fn draw_settings(&mut self, f: &mut Frame, r: Rect) {
        let n = THEMES.len() as u16;
        let orient_h = if self.osk { ROTATIONS.len() as u16 + 2 } else { 3 };
        // wide (landscape): the colours and the orientations side by side;
        // short: the font's sample left out
        let font_h = if r.height >= 20 { 5 } else { 3 };
        let (font, colours, orient) = if r.width >= 60 {
            let [font, rest] = Layout::vertical([Constraint::Length(font_h), Constraint::Min(1)]).areas(r);
            let [c, o] = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(rest);
            (font, Rect { height: c.height.min(n + 2), ..c }, Rect { height: o.height.min(orient_h), ..o })
        } else {
            let [font, c, o] = Layout::vertical([Constraint::Length(font_h), Constraint::Length(n + 2), Constraint::Length(orient_h)]).areas(r);
            (font, c, o)
        };
        // font size: - and + around it, a sample in it
        let b = Self::card("Font size");
        let inner = b.inner(font);
        f.render_widget(b, font);
        if self.osk {
            let row = Rect::new(inner.x, inner.y, inner.width, 1);
            let btn = |s: &str| Span::styled(s.to_string(), Style::new().fg(th().on_primary).bg(th().primary));
            f.render_widget(
                Paragraph::new(Line::from(vec![btn("  −  "), Span::raw(format!("  {} px  ", self.settings.px)), btn("  +  ")])),
                row,
            );
            let wpx = format!("  {} px  ", self.settings.px).chars().count() as u16;
            self.hits.push((Rect::new(row.x, row.y, 5, 1), Act::Font(-1)));
            self.hits.push((Rect::new(row.x + 5 + wpx, row.y, 5, 1), Act::Font(1)));
            if inner.height >= 3 {
                f.render_widget(
                    Paragraph::new(vec![Line::default(), Line::from(Span::styled("The quick brown fox · 0123456789", Style::new().fg(th().muted)))]),
                    Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1),
                );
            }
        } else {
            f.render_widget(Paragraph::new(Span::styled("the terminal's own (this is the terminal)", Style::new().fg(th().muted))), inner);
        }
        // colours: each scheme a row, its colours as swatches
        let b = Self::card("Colours");
        let inner = b.inner(colours);
        f.render_widget(b, colours);
        // (fewer rows than schemes: in columns, the swatches fewer)
        let per = inner.height.max(1) as usize;
        let ncol = THEMES.len().div_ceil(per) as u16;
        let cw = inner.width / ncol.max(1);
        for (i, t) in THEMES.iter().enumerate() {
            let cur = i == self.settings.theme;
            let cell = Rect::new(inner.x + (i / per) as u16 * cw, inner.y + (i % per) as u16, cw, 1).intersection(inner);
            let mut l = vec![Span::styled(if cur { "▶ " } else { "  " }, Style::new().fg(th().primary))];
            let sw: &[Color] = if ncol > 1 { &[t.bg, t.primary, t.text] } else { &[t.bg, t.surface, t.primary, t.text, t.warn] };
            for &c in sw {
                l.push(Span::styled("██", Style::new().fg(c)));
            }
            l.push(Span::styled(format!(" {}", t.name), if cur { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() }));
            self.hits.push((cell, Act::Theme(i)));
            f.render_widget(Paragraph::new(Line::from(l)), cell);
        }
        // orientation: the four quarter turns
        let b = Self::card("Orientation");
        let inner = b.inner(orient);
        f.render_widget(b, orient);
        if !self.osk {
            f.render_widget(Paragraph::new(Span::styled("the terminal's own", Style::new().fg(th().muted))), inner);
            return;
        }
        let lines: Vec<Line> = ROTATIONS
            .iter()
            .enumerate()
            .map(|(i, name)| {
                self.hits.push((Rect::new(inner.x, inner.y + i as u16, inner.width, 1), Act::Rotate(i as u8)));
                let cur = i as u8 == self.settings.rotation;
                Line::from(vec![
                    Span::styled(if cur { "▶ " } else { "  " }, Style::new().fg(th().primary)),
                    Span::styled(name.to_string(), if cur { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() }),
                ])
            })
            .collect();
        f.render_widget(Paragraph::new(lines), inner);
    }

    fn mx_event(&mut self, e: MxEvent) {
        match e {
            MxEvent::Status(s) => self.mx.status = s,
            MxEvent::LoggedIn(s) => {
                self.mx.status = format!("logged in as {}; syncing…", s.user_id);
                self.mx.session = Some(s);
                self.save_conf();
                self.mx.start();
            }
            MxEvent::LoggedOut => {
                self.mx.session = None;
                self.mx.rooms.clear();
                self.mx.status = "the server ended the session: log in again".into();
                self.save_conf();
            }
            MxEvent::Timeline { room, name, msgs, prev, reset } => {
                let shown = self.mx.rooms.get(self.mx.room).map(|r| r.id.clone());
                let r = match self.mx.rooms.iter_mut().position(|r| r.id == room) {
                    Some(i) => &mut self.mx.rooms[i],
                    None => {
                        self.mx.rooms.push(Room { id: room.clone(), name: room.clone(), msgs: VecDeque::new(), prev: None, loading: false });
                        self.mx.rooms.last_mut().unwrap()
                    }
                };
                if let Some(n) = name {
                    r.name = n;
                }
                if reset {
                    r.msgs.clear();
                    r.prev = prev;
                }
                r.msgs.extend(msgs);
                while r.msgs.len() > ROOM_MSGS {
                    r.msgs.pop_front();
                }
                // the rooms by their latest message; the one shown kept shown
                self.mx.rooms.sort_by_key(|r| std::cmp::Reverse(r.msgs.back().map(|m| m.ts).unwrap_or(0)));
                let shown = match &self.mx.want_room {
                    Some(w) if self.mx.rooms.iter().any(|r| &r.id == w) => self.mx.want_room.take(),
                    _ => shown,
                };
                if let Some(id) = shown {
                    self.mx.room = self.mx.rooms.iter().position(|r| r.id == id).unwrap_or(0);
                }
            }
            MxEvent::Older { room, msgs, prev } => {
                if let Some(r) = self.mx.rooms.iter_mut().find(|r| r.id == room) {
                    for m in msgs.into_iter().rev() {
                        r.msgs.push_front(m);
                    }
                    r.prev = prev;
                    r.loading = false;
                }
            }
        }
    }

    /// The shown room's messages before those it has (once at a time).
    fn mx_older(&mut self) {
        let (Some(s), Some(r)) = (self.mx.session.clone(), self.mx.rooms.get_mut(self.mx.room)) else { return };
        if r.loading || r.msgs.len() >= ROOM_MSGS {
            return;
        }
        if let Some(from) = r.prev.clone() {
            r.loading = true;
            matrix::older(s, r.id.clone(), from, self.mx.tx.clone());
        }
    }

    fn draw_chat(&mut self, f: &mut Frame, r: Rect) {
        let Some(s) = self.mx.session.clone() else {
            // the login form: each field a row to tap
            let b = Self::card("Matrix account");
            let inner = b.inner(r);
            f.render_widget(b, r);
            let fields = [
                ("Server", self.mx.server.clone(), Input::MxServer),
                ("User", self.mx.user.clone(), Input::MxUser),
                ("Password", "•".repeat(self.mx.pass.chars().count()), Input::MxPass),
            ];
            let mut lines = vec![];
            for (i, (k, v, input)) in fields.into_iter().enumerate() {
                let v = if v.is_empty() { Span::styled("(tap to type)", Style::new().fg(th().muted)) } else { Span::raw(v) };
                lines.push(Line::from(vec![Span::styled(format!("{k:<10}"), Style::new().fg(th().muted)), v]));
                self.hits.push((Rect::new(inner.x, inner.y + i as u16, inner.width, 1).intersection(inner), Act::Input(input)));
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(self.mx.status.clone(), Style::new().fg(th().warn))));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "The password is only sent to the server; the session it gives is kept, not the password.",
                Style::new().fg(th().muted),
            )));
            f.render_widget(Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: true }), inner);
            return;
        };
        let [head, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).areas(r);
        let status = if self.mx.status.is_empty() { String::new() } else { format!(" · {}", self.mx.status) };
        f.render_widget(Paragraph::new(Span::styled(format!(" {}{status}", s.user_id), Style::new().fg(th().muted))), head);
        // the rooms beside the messages when wide, above them when not
        let (rooms, msgs) = if body.width >= 80 {
            let [a, b] = Layout::horizontal([Constraint::Length(28), Constraint::Min(20)]).areas(body);
            (a, b)
        } else {
            let h = (self.mx.rooms.len() as u16 + 2).clamp(3, 8);
            let [a, b] = Layout::vertical([Constraint::Length(h), Constraint::Min(3)]).areas(body);
            (a, b)
        };
        let b = Self::card("Rooms");
        let inner = b.inner(rooms);
        f.render_widget(b, rooms);
        if self.mx.rooms.is_empty() {
            f.render_widget(Paragraph::new(Span::styled("syncing…", Style::new().fg(th().muted))), inner);
        }
        let h = inner.height as usize;
        let first = self.mx.room.saturating_sub(h.saturating_sub(1));
        for (i, room) in self.mx.rooms.iter().enumerate().skip(first).take(h) {
            let row = Rect::new(inner.x, inner.y + (i - first) as u16, inner.width, 1);
            let cur = i == self.mx.room;
            let st = if cur { Style::new().fg(th().on_primary).bg(th().primary) } else { Style::new() };
            f.render_widget(Paragraph::new(Span::styled(format!(" {}", room.name), st)).style(st), row);
            self.hits.push((row, Act::MxRoom(i)));
        }
        // the shown room's messages: wrapped, the newest at the bottom,
        // `scroll` lines up from there
        let room = self.mx.rooms.get(self.mx.room);
        let title = room.map(|r| r.name.clone()).unwrap_or_default();
        let b = Self::card(&title);
        let inner = b.inner(msgs);
        f.render_widget(b, msgs);
        let w = inner.width.max(1) as usize;
        let mut lines: Vec<Line> = vec![];
        if let Some(room) = room {
            if room.loading {
                lines.push(Line::from(Span::styled("loading older messages…", Style::new().fg(th().muted))));
            } else if room.prev.is_none() && !room.msgs.is_empty() {
                lines.push(Line::from(Span::styled("(the start of the room)", Style::new().fg(th().muted))));
            }
            for m in &room.msgs {
                let me = m.sender == s.user_id;
                let head = format!("{} {}: ", hhmm(m.ts), matrix::localpart(&m.sender));
                let who = Style::new().fg(if me { th().warn } else { th().primary }).add_modifier(Modifier::BOLD);
                for (j, piece) in wrap(&format!("{head}{}", m.body), w).into_iter().enumerate() {
                    lines.push(if j == 0 && piece.len() >= head.len() {
                        Line::from(vec![Span::styled(head.clone(), who), Span::raw(piece[head.len()..].to_string())])
                    } else {
                        Line::from(piece)
                    });
                }
            }
        }
        let h = inner.height as usize;
        self.mx.top = lines.len().saturating_sub(h);
        self.scroll = self.scroll.min(self.mx.top);
        let end = lines.len() - self.scroll;
        let shown: Vec<Line> = lines.drain(end.saturating_sub(h)..end).collect();
        f.render_widget(Paragraph::new(shown), inner);
    }

    fn draw_confirm(&mut self, f: &mut Frame, area: Rect) {
        let w = 44.min(area.width);
        let r = Rect::new(area.x + (area.width - w) / 2, area.y + area.height / 3, w, 6);
        f.render_widget(Clear, r);
        let b = Self::card("Power off?").style(Style::new().bg(th().surface));
        let inner = b.inner(r);
        f.render_widget(b, r);
        f.render_widget(Paragraph::new(vec![Line::from("Linux shuts down; Power starts iOS."), Line::default()]), inner);
        let y = inner.y + 2;
        self.hits.push((Rect::new(inner.x, y, 12, 1), Act::Confirm(false)));
        self.hits.push((Rect::new(inner.x + 14, y, 16, 1), Act::Confirm(true)));
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" n  Cancel  ", Style::new().bg(th().bg)),
                Span::raw("  "),
                Span::styled(" y  Power off ", Style::new().fg(th().on_primary).bg(th().primary)),
            ])),
            Rect::new(inner.x, y, inner.width, 1),
        );
    }
}

/// 5x7 pixel digits and a colon, a pixel two cells wide (about square).
const FONT5X7: [(char, [u8; 7]); 11] = [
    ('0', [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110]),
    ('1', [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110]),
    ('2', [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111]),
    ('3', [0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110]),
    ('4', [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010]),
    ('5', [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110]),
    ('6', [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110]),
    ('7', [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000]),
    ('8', [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110]),
    ('9', [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100]),
    (':', [0b0, 0b0, 0b1, 0b0, 0b1, 0b0, 0b0]),
];

/// The text's seven rows in the pixel font (characters it lacks left out).
fn big_text(t: &str) -> Vec<String> {
    let glyphs: Vec<(usize, [u8; 7])> =
        t.chars().filter_map(|c| FONT5X7.iter().find(|g| g.0 == c)).map(|g| (if g.0 == ':' { 1 } else { 5 }, g.1)).collect();
    (0..7)
        .map(|y| {
            glyphs
                .iter()
                .map(|(w, rows)| (0..*w).map(|x| if rows[y] >> (w - 1 - x) & 1 == 1 { "██" } else { "  " }).collect::<String>())
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect()
}

/// The Matrix page's state: the form, the session, the rooms.
struct Mx {
    server: String,
    user: String,
    pass: String, // (only until it is sent)
    session: Option<Session>,
    status: String,
    rooms: Vec<Room>,
    room: usize,
    /// the shown room's lines above the window at the top (draw_chat's)
    top: usize,
    /// the room shown when the TUI last ran, until it comes
    want_room: Option<String>,
    stop: Arc<AtomicBool>,
    tx: Sender<MxEvent>,
    rx: Receiver<MxEvent>,
}

struct Room {
    id: String,
    name: String,
    msgs: VecDeque<Msg>,
    prev: Option<String>, // where older messages start (none: the room's start)
    loading: bool,
}

impl Mx {
    /// The account as the config file keeps it, its session synced at once.
    fn new(conf: &str) -> Mx {
        let (tx, rx) = channel();
        let get = |k: &str| conf.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).map(str::to_string).filter(|v| !v.is_empty());
        let session = Session::parse(conf);
        let server = get("mx_server").or_else(|| session.as_ref().map(|s| s.base.clone())).unwrap_or_default();
        let user = get("mx_user").or_else(|| session.as_ref().map(|s| matrix::localpart(&s.user_id).to_string())).unwrap_or_default();
        let mut mx = Mx {
            server,
            user,
            pass: String::new(),
            session,
            status: String::new(),
            rooms: vec![],
            room: 0,
            top: 0,
            want_room: get("mx_room"),
            stop: Arc::new(AtomicBool::new(false)),
            tx,
            rx,
        };
        mx.start();
        mx
    }

    /// Its part of the config file: the form's server and user, the room
    /// shown, the session (not the password: never kept).
    fn text(&self) -> String {
        let room = self.rooms.get(self.room).map(|r| r.id.clone()).or_else(|| self.want_room.clone()).unwrap_or_default();
        let mut t = format!("mx_server={}\nmx_user={}\nmx_room={room}\n", self.server, self.user);
        if let Some(s) = &self.session {
            t += &s.text();
        }
        t
    }

    /// The sync thread for the session (the one before stopped).
    fn start(&mut self) {
        self.stop.store(true, Relaxed);
        self.stop = Arc::new(AtomicBool::new(false));
        if let Some(s) = self.session.clone() {
            self.status = "syncing…".into();
            matrix::sync(s, self.tx.clone(), self.stop.clone());
        }
    }

}

/// A file written so a crash or a power loss leaves the old one or the new
/// one, never half of one: beside it first, flushed to the disk, renamed
/// over it, the directory flushed (ext4 here commits every 30 s otherwise).
/// Root's alone (it can hold a login).
fn write_durably(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()
}

/// A message's local time, HH:MM.
fn hhmm(ms: u64) -> String {
    unsafe {
        let t = (ms / 1000) as _;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

/// Text in lines of at most `w` columns, broken at spaces where it can be.
fn wrap(text: &str, w: usize) -> Vec<String> {
    let mut out = vec![];
    for para in text.split('\n') {
        let mut line = String::new();
        let mut n = 0;
        for word in para.split(' ') {
            let wl = word.chars().count();
            if n > 0 && n + 1 + wl > w {
                out.push(std::mem::take(&mut line));
                n = 0;
            }
            if n > 0 {
                line.push(' ');
                n += 1;
            }
            // (a word longer than the line: cut)
            for c in word.chars() {
                if n == w {
                    out.push(std::mem::take(&mut line));
                    n = 0;
                }
                line.push(c);
                n += 1;
            }
        }
        out.push(line);
    }
    out
}

fn kv_lines(v: &[(String, String)]) -> Vec<Line<'static>> {
    v.iter().map(|(k, v)| Line::from(vec![Span::styled(format!("{k}  "), Style::new().fg(th().muted)), Span::raw(v.clone())])).collect()
}

/// Wake a suspended USB host by sending a Left-Shift tap over the HID keyboard
/// gadget (`/dev/hidg0`).
fn usb_wake(path: &str) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new().write(true).open(path).map_err(|e| format!("{path}: {e}"))?;
    f.write_all(&[0x02, 0, 0, 0, 0, 0, 0, 0]).map_err(|e| format!("write press: {e}"))?;
    std::thread::sleep(Duration::from_millis(50));
    f.write_all(&[0; 8]).map_err(|e| format!("write release: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn key(c: KeyCode) -> Ev {
        Ev::Key(KeyEvent::new(c, KeyModifiers::NONE))
    }

    #[test]
    fn pages_keys_and_clicks() {
        let mut a = App::new(None);
        let mut t = Terminal::new(TestBackend::new(76, 50)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        // the tabs are clickable: " 5 Pkgs " starts after four tabs
        let x = PAGES[..4].iter().enumerate().map(|(i, p)| format!(" {} {} ", i + 1, p).len() as u16).sum::<u16>();
        a.event(Ev::Click(x + 1, 1));
        assert_eq!(a.page, 4);
        // typing a package name, then Enter: an apk search of it, quoted
        a.event(key(KeyCode::Char('/')));
        for c in "htop; rm".chars() {
            a.event(key(KeyCode::Char(c)));
        }
        a.event(key(KeyCode::Enter));
        assert_eq!(a.pkg, "htop; rm");
        assert_eq!(a.job.as_ref().map(|j| j.1.as_str()), Some("apk 'search' '-v' 'htop; rm'"));
        a.event(key(KeyCode::Char('3')));
        assert_eq!(a.page, 2);
        t.draw(|f| a.draw(f)).unwrap();
        // the list's rows are clickable once there are rows
        a.devs = parse_bt("AA:BB:CC:DD:EE:FF  Keyboard\n11:22:33:44:55:66  Mouse\n");
        t.draw(|f| a.draw(f)).unwrap();
        let row = a.hits.iter().find(|h| matches!(h.1, Act::Select(1))).unwrap().0;
        a.event(Ev::Click(row.x + 2, row.y));
        assert_eq!(a.selected().unwrap().1, "Mouse");
        let buf = t.backend().buffer().clone();
        let text: String = buf.content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Mouse") && text.contains("Pair"));
    }

    #[test]
    fn big_clock_and_osk() {
        let t = big_text("1:0");
        assert_eq!(t.len(), 7);
        assert_eq!(t[0], "    ██            ██████  "); // 1, the colon's blank row, 0
        assert_eq!(t[2], "    ██      ██  ██    ████");
        let mut a = App::new(None);
        a.osk = true;
        let mut term = Terminal::new(TestBackend::new(69, 48)).unwrap();
        a.event(key(KeyCode::Char('7'))); // the Terminal: its command line focused on arrival
        term.draw(|f| a.draw(f)).unwrap();
        let tap = |a: &mut App, k: Osk| {
            let r = a.hits.iter().find(|h| matches!(&h.1, Act::Osk(x) if *x == k)).unwrap().0;
            a.event(Ev::Click(r.x, r.y + 1));
        };
        tap(&mut a, Osk::Char('e', 'E'));
        tap(&mut a, Osk::Shift);
        tap(&mut a, Osk::Char('c', 'C'));
        tap(&mut a, Osk::Char('h', 'H')); // shift is one character's
        tap(&mut a, Osk::Space);
        tap(&mut a, Osk::Char('o', 'O'));
        tap(&mut a, Osk::Back);
        assert_eq!(a.input.as_ref().unwrap().1, "eCh ");
        // Ctrl-U clears; Alt and Ctrl last a key; Ctrl-C drops the input
        tap(&mut a, Osk::Ctrl);
        tap(&mut a, Osk::Char('u', 'U'));
        assert_eq!(a.input.as_ref().unwrap().1, "");
        tap(&mut a, Osk::Alt);
        tap(&mut a, Osk::Char('x', 'X'));
        assert!(!a.alt && a.input.as_ref().unwrap().1.is_empty());
        for k in [Osk::Char('e', 'E'), Osk::Shift, Osk::Char('c', 'C'), Osk::Char('h', 'H'), Osk::Space] {
            tap(&mut a, k);
        }
        tap(&mut a, Osk::Enter);
        assert!(a.input.is_none());
        assert_eq!(a.job.as_ref().unwrap().1, "eCh ");
        for _ in 0..200 {
            a.poll();
            if a.job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        a.event(key(KeyCode::Char(':')));
        tap(&mut a, Osk::Ctrl);
        tap(&mut a, Osk::Char('c', 'C'));
        assert!(a.input.is_none() && !a.quit); // no job: the input dropped, not the TUI
        term.draw(|f| a.draw(f)).unwrap();
        assert!(!a.hits.iter().any(|h| matches!(h.1, Act::Osk(_)))); // gone with the input
    }

    #[test]
    fn typing_on_more_pages() {
        let mut a = App::new(None);
        a.osk = true;
        let mut t = Terminal::new(TestBackend::new(69, 48)).unwrap();
        let typ = |a: &mut App, s: &str| s.chars().for_each(|c| a.event(key(KeyCode::Char(c))));
        // Packages: the name focused on arrival, live; a result row the name
        a.event(key(KeyCode::Char('5')));
        assert!(matches!(a.input, Some((Input::Pkg, _))));
        typ(&mut a, "htop");
        assert_eq!(a.pkg, "htop");
        a.pkgs = parse_apk("htop-3.4.1-r0 - Interactive process viewer\nbtop-1.4-r0 - Monitor\n");
        t.draw(|f| a.draw(f)).unwrap();
        assert!(a.hits.iter().any(|h| matches!(h.1, Act::Osk(_))));
        let row = a.hits.iter().find(|h| matches!(h.1, Act::Select(1))).unwrap().0;
        a.event(Ev::Click(row.x + 3, row.y));
        assert_eq!((a.pkg.as_str(), a.input.as_ref().unwrap().1.as_str()), ("btop", "btop"));
        // Kernel: a filter, live
        a.kmsg.lines = [(6, "usb 1-1: new device".to_string()), (6, "sgx: up".to_string())].into();
        a.event(key(KeyCode::Esc));
        a.event(key(KeyCode::Char('8')));
        a.event(key(KeyCode::Char('/')));
        typ(&mut a, "USB");
        t.draw(|f| a.draw(f)).unwrap();
        let text: String = t.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("new device") && !text.contains("sgx: up"));
        // Wi-Fi with no network listed: its name, then its password
        a.event(key(KeyCode::Esc));
        a.event(key(KeyCode::Char('2')));
        a.event(key(KeyCode::Enter));
        assert!(matches!(a.input, Some((Input::WifiSsid, _))));
        typ(&mut a, "Cafe 5G");
        a.event(key(KeyCode::Enter));
        typ(&mut a, "p'w");
        a.event(key(KeyCode::Enter));
        assert_eq!(a.job.as_ref().unwrap().1, "wifi 'connect' 'Cafe 5G' 'p'\\''w'");
        // the keyboard by hand on a page without a field: its keys the hotkeys
        a.event(key(KeyCode::Char('1')));
        t.draw(|f| a.draw(f)).unwrap();
        let kb = a.hits.iter().find(|h| matches!(h.1, Act::Keyboard)).unwrap().0;
        a.event(Ev::Click(kb.x, kb.y));
        t.draw(|f| a.draw(f)).unwrap();
        let three = a.hits.iter().find(|h| matches!(&h.1, Act::Osk(Osk::Char('3', _)))).unwrap().0;
        a.event(Ev::Click(three.x, three.y));
        assert_eq!(a.page, 2);
    }

    #[test]
    fn settings_kept_and_fitted() {
        let s = Settings::parse("font=24\ntheme=Amber\nrotation=1\njunk\n");
        assert_eq!(s, Settings { px: 24, theme: 3, rotation: 1 });
        assert_eq!(Settings::parse(&s.text()), s);
        assert_eq!(Settings::parse("font=13\nrotation=7"), Settings { px: 18, theme: 0, rotation: 0 }); // not offered: the default
        let conf = std::env::temp_dir().join(format!("tui-conf-{}", std::process::id()));
        let mut a = App::new(Some(conf.clone()));
        a.osk = true;
        a.goto(9);
        a.event(key(KeyCode::Char('+')));
        a.event(key(KeyCode::Char('c')));
        a.event(key(KeyCode::Char('o')));
        assert_eq!(a.settings, Settings { px: 20, theme: 1, rotation: 1 });
        assert!(a.reconfigure && th().name == "Cascadia light");
        assert_eq!(Settings::parse(&std::fs::read_to_string(&conf).unwrap()), a.settings);
        let _ = std::fs::remove_file(&conf);
        // a tap on a scheme's row picks it
        let mut t = Terminal::new(TestBackend::new(69, 48)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        let row = a.hits.iter().find(|h| matches!(h.1, Act::Theme(4))).unwrap().0;
        a.event(Ev::Click(row.x + 4, row.y));
        assert_eq!(a.settings.theme, 4);
        a.event(Ev::Click(row.x, row.y - 4)); // (back to the first)
        // narrow (a big font in portrait): the tabs on two rows, all of them
        // tappable, the time as text
        let mut t = Terminal::new(TestBackend::new(40, 30)).unwrap();
        a.goto(0);
        t.draw(|f| a.draw(f)).unwrap();
        let tabs: Vec<Rect> = a.hits.iter().filter(|h| matches!(h.1, Act::Page(_))).map(|h| h.0).collect();
        assert_eq!(tabs.len(), PAGES.len());
        assert!(tabs.iter().any(|r| r.y == 2) && tabs.iter().all(|r| r.x + r.width <= 40));
        let text: String = t.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        let clock_row = big_text(&a.time.0)[3].clone(); // (a row of the pixel clock: not a gauge's)
        assert!(!text.contains(&clock_row) && text.contains(&a.time.0));
        // landscape at 20 px (85 x 32): the pixel clock, the keyboard closed
        let mut t = Terminal::new(TestBackend::new(85, 32)).unwrap();
        a.goto(0);
        t.draw(|f| a.draw(f)).unwrap();
        let text: String = t.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains(&big_text(&a.time.0)[3]));
        // short: every scheme still there to tap
        let mut t = Terminal::new(TestBackend::new(53, 15)).unwrap();
        a.goto(9);
        t.draw(|f| a.draw(f)).unwrap();
        for i in 0..THEMES.len() {
            assert!(a.hits.iter().any(|h| matches!(h.1, Act::Theme(j) if j == i) && h.0.width > 0 && h.0.height > 0), "scheme {i}");
        }
        THEME.store(0, Relaxed);
    }

    #[test]
    fn matrix_page() {
        assert_eq!(wrap("12:00 bob: hello there world", 12), ["12:00 bob:", "hello there", "world"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        let mut a = App::new(None);
        a.osk = true;
        let mut t = Terminal::new(TestBackend::new(69, 48)).unwrap();
        // logged out: the form, its fields one after the other
        a.event(key(KeyCode::Char('M')));
        assert_eq!(a.page, CHAT);
        assert!(matches!(a.input, Some((Input::MxServer, _))));
        let typ = |a: &mut App, s: &str| s.chars().for_each(|c| a.event(key(KeyCode::Char(c))));
        typ(&mut a, "example.invalid");
        a.event(key(KeyCode::Enter));
        typ(&mut a, "amy");
        a.event(key(KeyCode::Enter));
        assert!(matches!(a.input, Some((Input::MxPass, _))));
        t.draw(|f| a.draw(f)).unwrap();
        typ(&mut a, "s3cret");
        t.draw(|f| a.draw(f)).unwrap();
        let text: String = t.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("••••••") && !text.contains("s3cret"));
        a.event(key(KeyCode::Enter));
        assert_eq!((a.mx.server.as_str(), a.mx.user.as_str(), a.mx.pass.as_str()), ("example.invalid", "amy", "")); // (sent, not kept)
        // a session's rooms and messages (as the sync thread would hand them)
        a.mx_event(MxEvent::LoggedIn(Session { base: "https://x".into(), user_id: "@amy:x".into(), token: "t".into() }));
        a.mx.stop.store(true, Relaxed);
        let m = |ts, who: &str, body: &str| Msg { ts, sender: who.into(), body: body.into() };
        a.mx_event(MxEvent::Timeline { room: "!a:x".into(), name: Some("Lobby".into()), msgs: (0..40).map(|i| m(i, "@bob:x", &format!("line {i}"))).collect(), prev: Some("p1".into()), reset: true });
        a.mx_event(MxEvent::Timeline { room: "!b:x".into(), name: Some("Quiet".into()), msgs: vec![m(1, "@amy:x", "old")], prev: None, reset: true });
        a.input = None;
        t.draw(|f| a.draw(f)).unwrap();
        assert_eq!(a.mx.rooms[0].name, "Lobby"); // the latest message first
        let text: String = t.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("bob: line 39") && !text.contains("line 0 "));
        // scrolled to the top: older messages asked for, once
        a.event(Ev::Scroll(-1000));
        assert!(a.mx.rooms[0].loading && a.scroll == a.mx.top);
        a.mx_event(MxEvent::Older { room: "!a:x".into(), msgs: vec![m(0, "@cy:x", "earliest")], prev: None });
        t.draw(|f| a.draw(f)).unwrap();
        a.event(Ev::Scroll(-1000));
        t.draw(|f| a.draw(f)).unwrap();
        let text: String = t.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("cy: earliest") && text.contains("(the start of the room)"));
        // another room by its row
        let row = a.hits.iter().find(|h| matches!(h.1, Act::MxRoom(1))).unwrap().0;
        a.event(Ev::Click(row.x + 1, row.y));
        t.draw(|f| a.draw(f)).unwrap();
        let text: String = t.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("amy: old"));
    }

    #[test]
    fn config_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tui-keep-{}", std::process::id()));
        let conf = dir.join("tui.conf");
        // a matrix.conf of before: moved into the one file
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("matrix.conf"), "base=https://m.x\nuser_id=@amy:x\ntoken=t1\n").unwrap();
        let mut a = App::new(Some(conf.clone()));
        a.mx.stop.store(true, Relaxed);
        assert!(!dir.join("matrix.conf").exists());
        assert_eq!((a.mx.server.as_str(), a.mx.user.as_str()), ("https://m.x", "amy"));
        a.set(Settings { px: 24, theme: 2, rotation: 3 });
        let m = Msg { ts: 5, sender: "@b:x".into(), body: "hi".into() };
        for (id, ts) in [("!a:x", 9), ("!b:x", 5)] {
            a.mx_event(MxEvent::Timeline { room: id.into(), name: None, msgs: vec![Msg { ts, ..m.clone() }], prev: None, reset: true });
        }
        a.act(Act::MxRoom(1));
        assert_eq!(std::fs::metadata(&conf).unwrap().permissions().mode() & 0o777, 0o600);
        // the next run: all of it again, the room picked once it comes
        let mut b = App::new(Some(conf.clone()));
        b.mx.stop.store(true, Relaxed);
        assert_eq!(b.settings, Settings { px: 24, theme: 2, rotation: 3 });
        assert_eq!(b.mx.session.as_ref().map(|s| s.token.as_str()), Some("t1"));
        for (id, ts) in [("!a:x", 9), ("!b:x", 5)] {
            b.mx_event(MxEvent::Timeline { room: id.into(), name: None, msgs: vec![Msg { ts, ..m.clone() }], prev: None, reset: true });
        }
        assert_eq!(b.mx.rooms[b.mx.room].id, "!b:x");
        // logged out: the token gone, the server and the user kept
        b.act(Act::MxLogout);
        let c = App::new(Some(conf.clone()));
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(c.mx.session.is_none() && !text.contains("token="));
        assert_eq!((c.mx.server.as_str(), c.mx.user.as_str(), c.settings.px), ("https://m.x", "amy", 24));
        let _ = std::fs::remove_dir_all(&dir);
        THEME.store(0, Relaxed);
    }

    #[test]
    fn poweroff_asks_first() {
        let mut a = App::new(None);
        a.event(key(KeyCode::Char('6')));
        a.event(key(KeyCode::Char('P')));
        assert!(a.confirm_off);
        a.event(key(KeyCode::Char('n')));
        assert!(!a.confirm_off && a.job.is_none());
    }

    #[test]
    fn usb_wake_writes_shift_tap() {
        let p = std::env::temp_dir().join(format!("cascadia-tui-wake-{}", std::process::id()));
        std::fs::File::create(&p).unwrap();
        usb_wake(p.to_str().unwrap()).unwrap();
        let got = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(got, vec![0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(usb_wake("/nonexistent/cascadia-hidg0").is_err());
    }
}
