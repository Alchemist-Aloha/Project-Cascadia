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

mod sys;
use sys::*;

const TERM_LINES: usize = 200;

fn kv_model(v: Vec<(String, String)>) -> ModelRc<KV> {
    ModelRc::new(VecModel::from(v.into_iter().map(|(k, v)| KV { k: k.into(), v: v.into() }).collect::<Vec<_>>()))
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
        push_capped(&self.lines, strip_ansi(l).into(), TERM_LINES);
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
                nets.set_vec(parse_wifi(&out).into_iter().map(|(s, d)| NetRow { ssid: s.into(), detail: d.into() }).collect::<Vec<_>>());
            } else if cmd.starts_with("bluetooth 'scan'") {
                devs.set_vec(parse_bt(&out).into_iter().map(|(a, n)| DevRow { addr: a.into(), name: n.into() }).collect::<Vec<_>>());
            } else if cmd.starts_with("apk 'search'") {
                pkgs.set_vec(parse_apk(&out).into_iter().map(|(n, d)| PkgRow { name: n.into(), desc: d.into() }).collect::<Vec<_>>());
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
                ui.set_temps(kv_model(temps()));
                ui.set_power(power().into());
                ui.set_uptime(format!("up {}", dur(up as u64)).into());
                ui.set_ssh(kv_model(ssh_sessions(up)));
            }
            sensors_on.store(ui.get_page() == 8, std::sync::atomic::Ordering::Relaxed);
            if ui.get_page() == 7 {
                let warn = ui.get_kern_warn_only();
                let new = kmsg.drain();
                let refilter = kmsg_shown != Some(warn);
                if refilter {
                    kern.set_vec(kmsg.shown(warn, usize::MAX).map(SharedString::from).collect::<Vec<_>>());
                    kmsg_shown = Some(warn);
                } else {
                    for l in kmsg.shown(warn, new) {
                        push_capped(&kern, l.into(), KMSG_LINES);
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
    fn capped_log() {
        let m = VecModel::default();
        for l in ["a", "b", "c"] {
            push_capped(&m, l.into(), 2);
        }
        assert_eq!(m.iter().collect::<Vec<_>>(), vec![SharedString::from("b"), SharedString::from("c")]);
    }
}
