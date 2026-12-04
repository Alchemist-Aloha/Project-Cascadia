// Cascadia TUI: the Cascadia panel's pages in ratatui.
//
//   cascadia-tui          on the terminal it runs in (ssh, a Linux console)
//   cascadia-tui --gpu    on the iPad's screen itself: KMS and GLES2 on the
//                         SGX (gpu.rs), touch and keyboards from evdev
//
// Without a terminal (the kiosk starts it so) it takes the screen too.
// Settings (page 0): the screen's font size, orientation and the colours,
// kept in /etc/cascadia/tui.conf.
#[path = "../../cascadia-panel/src/sys.rs"]
#[allow(dead_code)]
mod sys;
mod app;
mod gpu;
mod matrix;
mod miniflux;

use app::{App, Ev};
use ratatui::crossterm::event::{self, Event, KeyEventKind, MouseButton, MouseEventKind};
use ratatui::crossterm::{execute, terminal};
use std::time::{Duration, Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let gpu = match std::env::args().nth(1).as_deref() {
        Some("--gpu") => true,
        Some("--term") => false,
        Some(_) => {
            eprintln!("usage: cascadia-tui [--gpu | --term]");
            std::process::exit(2);
        }
        None => (unsafe { libc::isatty(1) }) == 0,
    };
    let mut app = App::new(Some("/etc/cascadia/tui.conf".into()));
    if gpu {
        let (backend, input) = gpu::open(app.settings.px as f32)?;
        app.osk = true;
        let mut term = ratatui::Terminal::new(backend)?;
        let input = std::cell::RefCell::new(input);
        run(&mut app, |app| {
            // the settings into the backend (and the touch): the grid made again
            if std::mem::take(&mut app.reconfigure) {
                let s = app.settings;
                let t = &app::THEMES[s.theme];
                let g = term.backend_mut().configure(s.px, s.rotation, rgb3(t.bg), rgb3(t.text), rgb3(t.primary))?;
                input.borrow_mut().set_geom(g);
                term.clear()?;
            }
            // `echo N > /tmp/tui-snap`: page N, then what it drew in
            // /tmp/tui.rgba (RGBA, the screen's size), to check it remotely
            if let Ok(req) = std::fs::read_to_string("/tmp/tui-snap") {
                let _ = std::fs::remove_file("/tmp/tui-snap");
                if let Some(p) = req.trim().parse::<usize>().ok().filter(|p| (1..=app::PAGE_COUNT).contains(p)) {
                    app.goto(p - 1);
                }
                term.backend_mut().snap = true;
            }
            term.draw(|f| app.draw(f)).map(|_| ())?;
            Ok(())
        }, |timeout| input.borrow_mut().events(timeout))
    } else {
        terminal::enable_raw_mode()?;
        execute!(std::io::stdout(), terminal::EnterAlternateScreen, event::EnableMouseCapture)?;
        let mut term = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout()))?;
        let r = run(&mut app, |app| {
            term.draw(|f| app.draw(f)).map(|_| ())?;
            Ok(())
        }, term_events);
        terminal::disable_raw_mode()?;
        execute!(std::io::stdout(), event::DisableMouseCapture, terminal::LeaveAlternateScreen)?;
        r
    }
}

/// Draws when something changed, ticks once a second, hands the events on.
fn run(
    app: &mut App,
    mut draw: impl FnMut(&mut App) -> Result<(), Box<dyn std::error::Error>>,
    mut events: impl FnMut(Duration) -> std::io::Result<Vec<Ev>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut last = Instant::now();
    while !app.quit {
        app.poll();
        if app.dirty {
            app.dirty = false;
            draw(app)?;
        }
        let wait = Duration::from_secs(1).saturating_sub(last.elapsed()).min(Duration::from_millis(100));
        for e in events(wait)? {
            app.event(e);
        }
        if last.elapsed() >= Duration::from_secs(1) {
            last = Instant::now();
            app.tick();
        }
    }
    Ok(())
}

fn rgb3(c: ratatui::style::Color) -> [u8; 3] {
    match c {
        ratatui::style::Color::Rgb(r, g, b) => [r, g, b],
        _ => [0, 0, 0],
    }
}

fn term_events(timeout: Duration) -> std::io::Result<Vec<Ev>> {
    let mut v = vec![];
    if !event::poll(timeout)? {
        return Ok(v);
    }
    while event::poll(Duration::ZERO)? {
        match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => v.push(Ev::Key(k)),
            Event::Mouse(m) => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => v.push(Ev::Click(m.column, m.row)),
                MouseEventKind::ScrollUp => v.push(Ev::Scroll(-3)),
                MouseEventKind::ScrollDown => v.push(Ev::Scroll(3)),
                _ => {}
            },
            Event::Resize(..) => v.push(Ev::Scroll(0)),
            _ => {}
        }
    }
    Ok(v)
}
