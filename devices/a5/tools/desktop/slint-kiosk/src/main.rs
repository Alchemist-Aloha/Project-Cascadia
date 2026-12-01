// A fullscreen Slint kiosk on the glass: clock, date, and an SNMPv3 agent's
// system info.  Drawn by Slint's linuxkms backend on the GPU (femtovg ->
// GLES2 -> SGX).
//
//   slint-kiosk               the kiosk
//   slint-kiosk --snmp-once   poll the configured agent once, print, exit
mod snmp;

slint::slint! {
    #[edition = "1.19"]
    component Row inherits HorizontalLayout {
        in property <string> label;
        in property <string> value;
        spacing: 16px;
        Text { text: label; width: 170px; font-size: 26px; color: #8a94a8; }
        Text { text: value; font-size: 26px; color: #e8ecf4; wrap: word-wrap; horizontal-stretch: 1; }
    }

    export component Kiosk inherits Window {
        in property <string> time;
        in property <string> date;
        in property <string> target;
        in property <string> sys-name;
        in property <string> sys-descr;
        in property <string> sys-uptime;
        in property <string> sys-location;
        in property <string> status;
        in property <bool> ok;
        background: #10141c;

        VerticalLayout {
            padding: 40px;
            spacing: 20px;
            alignment: center;
            Text { text: time; font-size: 140px; color: #e8ecf4; horizontal-alignment: center; }
            Text { text: date; font-size: 40px; color: #8a94a8; horizontal-alignment: center; }
            Rectangle {
                border-radius: 24px;
                background: #1a2030;
                VerticalLayout {
                    padding: 28px;
                    spacing: 14px;
                    HorizontalLayout {
                        spacing: 12px;
                        Rectangle { width: 16px; height: 16px; y: 12px; border-radius: 8px; background: ok ? #22c55e : #ef4444; }
                        Text { text: "SNMPv3 · " + target; font-size: 28px; color: #e8ecf4; }
                    }
                    Row { label: "Name"; value: sys-name; }
                    Row { label: "Uptime"; value: sys-uptime; }
                    Row { label: "Location"; value: sys-location; }
                    Row { label: "Description"; value: sys-descr; }
                    Text { text: status; font-size: 22px; color: ok ? #8a94a8 : #f87171; wrap: word-wrap; }
                }
            }
        }
    }
}

fn now(fmt: &str) -> String {
    // shortcut: localtime via busybox `date`; fine for a clock, use a tz crate if this grows.
    std::process::Command::new("date")
        .arg(fmt)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn load_conf() -> Result<snmp::Conf, String> {
    let path = std::env::var("KIOSK_SNMP_CONF").unwrap_or(snmp::CONF.into());
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    snmp::parse_conf(&text).map_err(|e| format!("{path}: {e}"))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().any(|a| a == "--snmp-once") {
        let conf = load_conf()?;
        let target = conf.target.clone();
        let info = snmp::Poller::new(conf).poll()?;
        println!("{target}\n  name:     {}\n  uptime:   {}\n  location: {}\n  descr:    {}", info.name, info.uptime, info.location, info.descr);
        return Ok(());
    }

    let ui = Kiosk::new()?;
    let tick = {
        let ui = ui.as_weak();
        move || {
            if let Some(ui) = ui.upgrade() {
                ui.set_time(now("+%H:%M:%S").into());
                ui.set_date(now("+%A %e %B %Y").into());
            }
        }
    };
    tick();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), tick);

    match load_conf() {
        Err(e) => ui.set_status(format!("not configured — {e}").into()),
        Ok(conf) => {
            ui.set_target(conf.target.clone().into());
            ui.set_status("connecting…".into());
            let weak = ui.as_weak();
            // UDP polls block for up to the timeout: off the UI thread
            std::thread::spawn(move || {
                let every = conf.interval;
                let mut poller = snmp::Poller::new(conf);
                loop {
                    let r = poller.poll();
                    let at = now("+%H:%M:%S");
                    let _ = weak.upgrade_in_event_loop(move |ui| match r {
                        Ok(i) => {
                            ui.set_ok(true);
                            ui.set_sys_name(i.name.into());
                            ui.set_sys_uptime(i.uptime.into());
                            ui.set_sys_location(i.location.into());
                            ui.set_sys_descr(i.descr.into());
                            ui.set_status(format!("updated {at}").into());
                        }
                        // the last good values stay on screen, the status says what failed
                        Err(e) => {
                            ui.set_ok(false);
                            ui.set_status(format!("{at}: {e}").into());
                        }
                    });
                    std::thread::sleep(every);
                }
            });
        }
    }
    ui.run()?;
    Ok(())
}
