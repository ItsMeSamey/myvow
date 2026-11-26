mod app;
mod audio;
mod smoke;
mod ui;

use std::{
    env,
    io::{self, IsTerminal},
    process::ExitCode,
    time::Instant,
};

use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, Event, KeyEventKind, MouseButton, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};

use crate::{
    app::App,
    ui::{Hit, View},
};

pub(crate) const APP_NAME: &str = "VOW Voiceover Wi-Fi";

const USAGE: &str = "  airbridge-desktop           Open the terminal interface\n  airbridge-desktop --devices List local PulseAudio/PipeWire routes\n  airbridge-desktop --smoke   Test pairing and stereo PCM on loopback\n";

fn main() -> ExitCode {
    let result = match env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
        [] => terminal_ui(),
        [arg] if arg == "--smoke" => smoke::run(),
        [arg] if arg == "--devices" => list_devices(),
        [arg] if arg == "--help" || arg == "-h" => {
            print!("{APP_NAME}\n\n{USAGE}");
            Ok(())
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unknown arguments. Use --help for usage.",
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("VOW: {error}");
            ExitCode::FAILURE
        }
    }
}

fn list_devices() -> io::Result<()> {
    let devices = audio::discover()?;
    for (title, devices) in [
        ("Capture sources", devices.captures),
        ("Playback outputs", devices.outputs),
    ] {
        println!("{title}");
        if devices.is_empty() {
            println!("  (none)");
        }
        for device in devices {
            println!("  {}  [{}]", device.title(), device.name);
        }
    }
    Ok(())
}

struct TerminalMode;

impl TerminalMode {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableFocusChange,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = disable_raw_mode();
    }
}

fn terminal_ui() -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "A terminal is required for the interface. Use --smoke or --devices without one.",
        ));
    }
    let _mode = TerminalMode::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut view = View::new();
    let mut app = App::new();
    let mut redraw = true;
    let mut last_tick = Instant::now();
    while !app.quit {
        let now = Instant::now();
        if app
            .tick_interval()
            .is_some_and(|interval| now.duration_since(last_tick) >= interval)
        {
            redraw |= app.tick(now);
            last_tick = now;
        }
        if redraw {
            terminal.draw(|frame| view.draw(frame, &mut app))?;
        }
        if let Some(interval) = app.tick_interval() {
            let wait = (last_tick + interval).saturating_duration_since(Instant::now());
            if !event::poll(wait)? {
                redraw = false;
                continue;
            }
        }
        let event = event::read()?;
        redraw = matches!(&event,
            Event::Key(key) if key.kind != KeyEventKind::Release
        ) || matches!(
            &event,
            Event::Paste(_) | Event::FocusLost | Event::Resize(_, _)
        );
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
            Event::Paste(text) => app.paste(text),
            Event::FocusLost => app.hide_on_focus_loss(),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(hit) = view.click(mouse.column, mouse.row) {
                        redraw = true;
                        match hit {
                            Hit::Field(field) => app.activate(field),
                            Hit::Choice(index) => app.choose(index),
                            Hit::Help => app.help(),
                            Hit::Close => app.close_overlay(),
                            Hit::Save => app.save_edit(),
                            Hit::Cursor(index) => app.place_cursor(index),
                        }
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    redraw = true;
                    let scroll = if app.overlay.is_some() {
                        &mut app.overlay_scroll
                    } else {
                        &mut app.body_scroll
                    };
                    scroll.shift(if mouse.kind == MouseEventKind::ScrollUp {
                        -3
                    } else {
                        3
                    });
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(())
}
