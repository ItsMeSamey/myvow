mod app;
mod audio;
mod audio_preference_store;
mod connection_intent_store;
mod ipc;
mod media;
mod media_art;
mod service;
mod smoke;
mod ui;
mod virtual_audio;
mod wake;

use std::{
    env,
    io::{self, IsTerminal},
    process::ExitCode,
    time::{Duration, Instant},
};

use crossterm::{
    event::{
        self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture,
        Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};

use crate::{
    app::{App, ServiceAction},
    service::ServiceController,
    ui::{Hit, View},
};

pub(crate) const APP_NAME: &str = "VOW";

const USAGE: &str = "  airbridge-desktop                   Open the terminal interface\n  airbridge-desktop --install-service  Install the systemd user unit\n  airbridge-desktop --devices          List local PulseAudio/PipeWire routes\n  airbridge-desktop --artwork-license  Print the bundled image library notices\n  airbridge-desktop --dbus-license     Print the desktop D-Bus licenses and source information\n  airbridge-desktop --lc3-license      Print the bundled LC3 license\n  airbridge-desktop --opus-license     Print the bundled Opus and libopus_sys notices\n  airbridge-desktop --smoke            Test pairing and stereo LC3 on loopback\n";
const UI_POLL_INTERVAL: Duration = Duration::from_millis(60);
// Retry private IPC every two seconds until the service manager or the daemon confirms startup.
const INITIAL_DAEMON_PROBE_INTERVAL: Duration = Duration::from_secs(2);
const DAEMON_STATUS_GRACE: Duration = Duration::from_secs(1);

fn main() -> ExitCode {
    let result = match env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
        [] => terminal_ui(),
        [arg] if arg == "--daemon" => ipc::run_daemon(),
        [arg] if arg == "--desktop-media-session" => media::desktop_bus::run(),
        [arg] if arg == "--install-service" => service::install_service(),
        [arg] if arg == "--service-notify" => service::notify_service(),
        [arg] if arg == "--smoke" => smoke::run(),
        [arg] if arg == media_art::THUMBNAIL_MODE => media_art::run_thumbnail(),
        [arg] if arg == "--devices" => list_devices(),
        [arg] if arg == "--artwork-license" => {
            print!("{}", include_str!("../notices/artwork.txt"));
            Ok(())
        }
        [arg] if arg == "--dbus-license" => {
            print!("{}", include_str!("../notices/dbus.txt"));
            Ok(())
        }
        [arg] if arg == "--lc3-license" => {
            print!(
                "{}\n{}",
                include_str!("../../airbridge-core/vendor/notices/liblc3/NOTICE.txt"),
                include_str!("../../airbridge-core/vendor/notices/liblc3/LICENSE"),
            );
            Ok(())
        }
        [arg] if arg == "--opus-license" => {
            println!(
                "{}\n\n{}\n\n{}\n\n{}\n\n{}",
                include_str!("../../airbridge-core/vendor/notices/opus/NOTICE.txt").trim_end(),
                include_str!("../../airbridge-core/vendor/notices/opus/COPYING").trim_end(),
                include_str!("../../airbridge-core/vendor/notices/opus/LICENSE_PLEASE_READ.txt")
                    .trim_end(),
                include_str!("../../airbridge-core/vendor/notices/opus/libopus_sys-LICENSE")
                    .trim_end(),
                include_str!("../../airbridge-core/vendor/notices/opus/libopus_sys-LICENSE-old")
                    .trim_end(),
            );
            Ok(())
        }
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
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = disable_raw_mode();
    }
}

#[derive(Default)]
struct DaemonStatus {
    confirmed: bool,
    next_initial_probe: Option<Instant>,
    failure: Option<StatusFailure>,
}

struct StatusFailure {
    first: Instant,
    latest: Instant,
    error: io::Error,
}

impl DaemonStatus {
    fn tick(
        &mut self,
        app: &mut App,
        manager_running: Option<bool>,
        busy: bool,
        updates: Vec<ipc::Update>,
        now: Instant,
    ) -> (bool, bool) {
        if manager_running == Some(false) {
            return (self.stopped(app), false);
        }
        self.confirmed |= manager_running == Some(true);
        let mut redraw = false;
        for update in updates {
            redraw |= self.update(app, update, now);
        }
        redraw |= app.expire_direction_confirmations(now);
        redraw |= self.show_outage(app, busy);
        let poll = self.confirmed || self.next_initial_probe.is_none_or(|due| now >= due);
        if poll && !self.confirmed {
            self.next_initial_probe = Some(now + INITIAL_DAEMON_PROBE_INTERVAL);
        }
        (redraw, poll)
    }

    fn update(&mut self, app: &mut App, update: ipc::Update, now: Instant) -> bool {
        match update {
            ipc::Update::Status(Ok(snapshot)) => {
                self.confirmed = true;
                self.failure = None;
                app.apply_status(snapshot, now)
            }
            ipc::Update::Action(action, Ok(snapshot)) => {
                self.confirmed = true;
                self.failure = None;
                app.finish_direction_edit(&action)
                    | app.finish_preference_edit(&action)
                    | app.finish_codec_edit(&action)
                    | app.finish_media_admission(&action)
                    | app.apply_snapshot_at(snapshot, now)
            }
            ipc::Update::Status(Err(error)) => {
                if self.confirmed {
                    let first = self.failure.as_ref().map_or(now, |failure| failure.first);
                    self.failure = Some(StatusFailure {
                        first,
                        latest: now,
                        error,
                    });
                }
                false
            }
            ipc::Update::Action(action, Err(error)) => {
                if error.kind() == io::ErrorKind::TimedOut
                    && app.wait_for_direction_confirmation(&action, now)
                {
                    return false;
                }
                app.show_action_error(action, error.to_string());
                true
            }
        }
    }

    fn show_outage(&self, app: &mut App, busy: bool) -> bool {
        // Status polls wait for queued actions. Only another failed poll can
        // establish that the outage persisted through the grace period.
        let Some(failure) = self
            .failure
            .as_ref()
            .filter(|failure| failure.latest.duration_since(failure.first) >= DAEMON_STATUS_GRACE)
        else {
            return false;
        };
        app.daemon_status_unavailable((!busy).then(|| {
            if failure.error.kind() == io::ErrorKind::InvalidData
                && failure.error.to_string() == ipc::PROTOCOL_MISMATCH
            {
                "The VOW service is using a different version. Restart it in Settings."
            } else {
                "Could not reach the VOW daemon."
            }
            .into()
        }))
    }

    fn stopped(&mut self, app: &mut App) -> bool {
        *self = Self::default();
        app.clear_daemon()
    }
}

fn terminal_ui() -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "A terminal is required. Use --smoke or --devices without one.",
        ));
    }
    let _mode = TerminalMode::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut view = View::new();
    let mut app = App::new();
    let mut service = ServiceController::new();
    let mut client = ipc::Client::new();
    let mut daemon_status = DaemonStatus::default();
    let mut redraw = true;
    let mut next_tick = Instant::now();
    while !app.quit {
        let now = Instant::now();
        if now >= next_tick {
            redraw |= app.tick();
            redraw |= service.tick();
            let (daemon_changed, poll_daemon) = daemon_status.tick(
                &mut app,
                service.last_known_running(),
                service.status().busy,
                client.take_updates(),
                now,
            );
            redraw |= daemon_changed;
            let actions = app.take_ready_actions(client.actions_pending());
            if poll_daemon || !actions.is_empty() {
                client.poll(actions);
            }
            redraw |= app.nearby_refreshing();
            next_tick = now + UI_POLL_INTERVAL;
        }
        if redraw || view.next_animation_frame().is_some_and(|due| now >= due) {
            terminal.draw(|frame| view.draw(frame, &mut app, service.status()))?;
        }
        let deadline = view
            .next_animation_frame()
            .map_or(next_tick, |due| due.min(next_tick));
        let wait = deadline.saturating_duration_since(Instant::now());
        redraw = false;
        if !event::poll(wait)? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                dispatch_key(&mut app, &mut view, key);
                redraw = true;
            }
            Event::Resize(_, _) | Event::FocusLost => {
                view.set_pointer(None);
                app.cancel_control_edit();
                redraw = true;
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Moved => {
                    redraw = view.set_pointer(Some((mouse.column, mouse.row)));
                    if !app.editing_control() {
                        redraw |= match view.hit_at(mouse.column, mouse.row) {
                            Some(Hit::Field(field)) => app.hover_field(field),
                            Some(Hit::Choice(index)) => app.hover_choice(index),
                            _ => false,
                        };
                    }
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    view.set_pointer(Some((mouse.column, mouse.row)));
                    if let Some(hit) = view.hit_at(mouse.column, mouse.row) {
                        match hit {
                            Hit::Field(crate::app::Field::Seek(player)) => {
                                app.cancel_preference();
                                if let Some((offset, extent)) =
                                    view.seek_offset(player, mouse.column)
                                {
                                    app.begin_pointer_seek(player, offset, extent);
                                }
                            }
                            Hit::Field(crate::app::Field::PlaybackPriority) => {
                                if let Some((offset, extent)) = view.preference_offset(mouse.column)
                                {
                                    app.begin_pointer_preference(offset, extent);
                                }
                            }
                            _ => {
                                app.cancel_control_edit();
                                activate_pointer_hit(&mut app, &mut view, hit);
                            }
                        }
                    } else {
                        app.cancel_control_edit();
                    }
                    redraw = true;
                }
                MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                    if app.pointer_preference() {
                        view.set_pointer(Some((mouse.column, mouse.row)));
                        if let Some((offset, extent)) = view.preference_offset(mouse.column) {
                            app.move_pointer_preference(offset, extent);
                        } else {
                            app.cancel_preference();
                        }
                        if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                            app.finish_pointer_preference();
                        }
                        redraw = true;
                    } else if let Some(player) = app.pointer_seek_player() {
                        view.set_pointer(Some((mouse.column, mouse.row)));
                        if let Some((offset, extent)) = view.seek_offset(player, mouse.column) {
                            app.move_pointer_seek(offset, extent);
                        }
                        if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                            app.finish_pointer_seek();
                        }
                        redraw = true;
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    app.cancel_control_edit();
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
        let actions = app.take_ready_actions(client.actions_pending());
        if !actions.is_empty() {
            client.poll(actions);
        }
        for action in app.take_service_actions() {
            redraw |= match action {
                ServiceAction::ToggleRunning => service.toggle_running(),
                ServiceAction::ToggleEnabled => service.toggle_enabled(),
            };
        }
    }
    Ok(())
}

fn activate_pointer_hit(app: &mut App, view: &mut View, hit: Hit) {
    activate_hit(app, hit);
    // A click can remove a picker or move the page under these coordinates.
    // Only a fresh mouse movement may supply the next keyboard hover target.
    view.set_pointer(None);
}

fn dispatch_key(app: &mut App, view: &mut View, key: crossterm::event::KeyEvent) {
    let hovered = if !app.editing_control()
        && key.modifiers == KeyModifiers::NONE
        && matches!(key.code, KeyCode::Enter | KeyCode::Char(' '))
    {
        view.hovered_hit()
    } else {
        None
    };
    view.set_pointer(None);
    if let Some(hit) = hovered {
        activate_hit(app, hit);
    } else {
        app.key(key);
    }
}

fn activate_hit(app: &mut App, hit: Hit) {
    match hit {
        Hit::Field(field) => app.activate(field),
        Hit::Choice(index) => app.choose(index),
        Hit::Help => app.help(),
        Hit::Close => app.close_overlay(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{DaemonCommand, DaemonSnapshot, Field, Notice};
    use airbridge_core::{
        discovery::{Device as Peer, DeviceKind},
        MediaAction, MediaPlayback, MediaPlayer, MediaSnapshot, Stats,
    };

    fn connected_snapshot() -> DaemonSnapshot {
        let mut snapshot = DaemonSnapshot::default();
        snapshot.live = Some(
            serde_json::from_value(serde_json::json!({
                "id": "link",
                "session_id": "session",
                "peer_name": "Nearby phone",
                "stats": Stats { peer: Some("127.0.0.1:49760".parse().unwrap()), ..Default::default() },
                "phase": "Running",
                "dropped_frames": 0,
            }))
            .unwrap(),
        );
        snapshot
    }

    fn missed_status() -> ipc::Update {
        ipc::Update::Status(Err(io::Error::new(io::ErrorKind::TimedOut, "Timed out.")))
    }

    #[test]
    fn unknown_service_probes_quietly_then_tracks_the_daemon_and_its_outages() {
        let start = Instant::now();
        let mut app = App::new();
        let mut daemon = DaemonStatus::default();
        let mut tick = |app: &mut App, manager, updates, offset| {
            daemon.tick(app, manager, false, updates, start + offset).1
        };
        assert!(tick(&mut app, None, vec![], Duration::ZERO));
        assert!(!tick(
            &mut app,
            None,
            vec![missed_status()],
            UI_POLL_INTERVAL
        ));
        assert!(!tick(&mut app, None, vec![], DAEMON_STATUS_GRACE));
        assert!(app.visible_notice().is_none());

        let retry = INITIAL_DAEMON_PROBE_INTERVAL;
        assert!(tick(&mut app, None, vec![], retry));
        let connected = || ipc::Update::Status(Ok(connected_snapshot()));
        let attached = retry + UI_POLL_INTERVAL;
        assert!(tick(&mut app, None, vec![connected()], attached));
        assert!(app.live.is_some());

        let first_miss = attached + UI_POLL_INTERVAL;
        assert!(tick(&mut app, None, vec![missed_status()], first_miss));
        assert!(app.live.is_some());
        let expired = first_miss + DAEMON_STATUS_GRACE;
        assert!(tick(&mut app, None, vec![missed_status()], expired));
        assert!(app.live.is_some());
        assert!(app.visible_notice().is_some());
        assert!(tick(
            &mut app,
            None,
            vec![connected()],
            expired + UI_POLL_INTERVAL
        ));
        assert!(app.live.is_some());
        assert!(app.visible_notice().is_none());

        assert!(!tick(
            &mut app,
            Some(false),
            vec![connected()],
            expired + 2 * UI_POLL_INTERVAL
        ));
        assert!(app.live.is_none());
    }

    #[test]
    fn short_poll_failure_keeps_connected_home_and_open_overlay() {
        let now = Instant::now();
        let mut app = App::new();
        let mut daemon = DaemonStatus::default();
        let snapshot = connected_snapshot();
        let mut tick =
            |app: &mut App, updates, offset| daemon.tick(app, None, false, updates, now + offset).0;
        tick(
            &mut app,
            vec![ipc::Update::Status(Ok(snapshot.clone()))],
            Duration::ZERO,
        );
        app.help();
        assert!(!tick(&mut app, vec![missed_status()], Duration::ZERO));
        let recovered_at = Duration::from_millis(750);
        assert!(!tick(&mut app, vec![], recovered_at));
        assert!(app.live.is_some());
        assert!(app.overlay.is_some());
        assert!(app.visible_notice().is_none());

        tick(
            &mut app,
            vec![ipc::Update::Status(Ok(snapshot))],
            recovered_at,
        );
        assert!(!tick(&mut app, vec![], DAEMON_STATUS_GRACE));
        assert!(app.live.is_some());
        assert!(app.overlay.is_some());
        assert!(app.visible_notice().is_none());
    }

    #[test]
    fn one_status_timeout_keeps_two_players_and_device_notices_until_a_fresh_reply() {
        let now = Instant::now();
        let mut app = App::new();
        let mut daemon = DaemonStatus::default();
        let mut snapshot = connected_snapshot();
        snapshot.known_peers.push(Peer {
            id: "tablet".into(),
            name: "Tablet".into(),
            kind: DeviceKind::Android,
        });
        let live = snapshot.live.as_mut().unwrap();
        live.peer = Some(Peer {
            id: "phone".into(),
            name: live.peer_name.clone(),
            kind: DeviceKind::Android,
        });
        live.stats.audio_error_permille = Some(250);
        let player = |id, name: &str| MediaPlayer {
            id,
            name: name.into(),
            title: None,
            artist: None,
            playback: MediaPlayback::Paused,
            can_play: true,
            can_pause: false,
            can_next: false,
            can_previous: false,
            can_seek_backward: false,
            can_seek_forward: false,
            can_rewind: false,
            can_fast_forward: false,
            position_ms: None,
            duration_ms: None,
            seek_token: None,
        };
        live.media = MediaSnapshot {
            supported: true,
            players: vec![player(1, "Music"), player(2, "Radio")],
        };
        daemon.tick(
            &mut app,
            None,
            false,
            vec![ipc::Update::Status(Ok(snapshot.clone()))],
            now,
        );
        let play = MediaAction::Play;
        let media_action = app.capture_action(DaemonCommand::MediaAction {
            session_id: "session".into(),
            player_id: 1,
            action: play,
        });
        let forget_action = app.capture_action(DaemonCommand::Forget {
            peer_id: "tablet".into(),
        });
        daemon.tick(
            &mut app,
            None,
            false,
            vec![
                ipc::Update::Action(media_action, Err(io::Error::other("Player error"))),
                ipc::Update::Action(forget_action, Err(io::Error::other("Forget error"))),
            ],
            now,
        );
        app.focus(Field::Media(2, play));
        let check_retained = |app: &App| {
            assert!(app.active_live().is_some());
            assert!(app.fields().contains(&Field::Media(1, play)));
            assert!(app.fields().contains(&Field::Media(2, play)));
            assert_eq!(app.focus, Field::Media(2, play));
            assert!(app.visible_notice().is_none());
            let notices: Vec<_> = app
                .peer_notices()
                .map(|notice| (notice.peer.id.as_str(), notice.message.clone()))
                .collect();
            assert_eq!(
                notices,
                [
                    ("phone", Notice::Error("Player error".into())),
                    ("tablet", Notice::Error("Forget error".into())),
                ]
            );
        };
        check_retained(&app);
        let error_deadline = app.displayed_metrics.error_until.unwrap();
        let miss = now + UI_POLL_INTERVAL;
        daemon.tick(&mut app, None, false, vec![missed_status()], miss);

        // The client suspends status polls while it waits for queued actions.
        let unobserved = miss + DAEMON_STATUS_GRACE;
        let (_, poll) = daemon.tick(&mut app, None, false, vec![], unobserved);
        assert!(poll);
        check_retained(&app);
        assert!(error_deadline < unobserved);
        assert_eq!(app.displayed_metrics.error_until, Some(error_deadline));

        let mut other_client = App::new();
        other_client.apply_status(snapshot.clone(), now);
        assert!(other_client.peer_notices().next().is_none());

        daemon.tick(
            &mut app,
            None,
            false,
            vec![ipc::Update::Status(Ok(snapshot))],
            unobserved + UI_POLL_INTERVAL,
        );
        check_retained(&app);
    }

    #[test]
    fn prolonged_status_outage_retains_presentation_until_status_or_action_recovers() {
        for manager in [None, Some(true)] {
            for busy in [false, true] {
                for action_reply in [false, true] {
                    let now = Instant::now();
                    let mut app = App::new();
                    let mut daemon = DaemonStatus::default();
                    let snapshot = connected_snapshot();
                    daemon.update(&mut app, ipc::Update::Status(Ok(snapshot.clone())), now);
                    app.help();
                    daemon.update(&mut app, missed_status(), now);
                    daemon.update(&mut app, missed_status(), now + Duration::from_millis(750));
                    let deadline = now + DAEMON_STATUS_GRACE;
                    assert!(!daemon.tick(&mut app, manager, busy, vec![], deadline).0);
                    assert!(app.live.is_some());
                    assert!(
                        daemon
                            .tick(&mut app, manager, busy, vec![missed_status()], deadline)
                            .0
                    );
                    assert!(app.active_live() == snapshot.active_live());
                    assert!(app.overlay.is_some());
                    assert!(
                        matches!(app.visible_notice(), Some(Notice::Error(text)) if text.contains("Showing last known status"))
                    );
                    assert!(
                        !daemon
                            .tick(&mut app, manager, busy, vec![], deadline + UI_POLL_INTERVAL)
                            .0
                    );

                    let recovery = if action_reply {
                        ipc::Update::Action(
                            app.capture_action(DaemonCommand::MediaAction {
                                session_id: "session".into(),
                                player_id: 17,
                                action: MediaAction::Pause,
                            }),
                            Ok(snapshot),
                        )
                    } else {
                        ipc::Update::Status(Ok(snapshot))
                    };
                    assert!(daemon.update(&mut app, recovery, deadline + 2 * UI_POLL_INTERVAL));
                    assert!(app.live.is_some());
                    assert!(app.overlay.is_some());
                    assert!(app.visible_notice().is_none());
                    assert!(app.take_actions().is_empty());
                }
            }
        }
    }

    #[test]
    fn confirmed_stopped_daemon_clears_retained_status_before_any_queued_reply() {
        let now = Instant::now();
        let mut app = App::new();
        let mut daemon = DaemonStatus::default();
        let snapshot = connected_snapshot();
        daemon.update(&mut app, ipc::Update::Status(Ok(snapshot.clone())), now);
        app.help();
        daemon.update(&mut app, missed_status(), now);
        daemon.tick(
            &mut app,
            Some(true),
            false,
            vec![missed_status()],
            now + DAEMON_STATUS_GRACE,
        );
        assert!(app.live.is_some() && app.overlay.is_some());
        let (redraw, poll) = daemon.tick(
            &mut app,
            Some(false),
            false,
            vec![ipc::Update::Status(Ok(snapshot))],
            now + DAEMON_STATUS_GRACE + UI_POLL_INTERVAL,
        );
        assert!(redraw);
        assert!(!poll);
        assert!(app.live.is_none() && app.overlay.is_none());
        assert!(app.visible_notice().is_none());
        assert!(app.take_actions().is_empty());
    }

    #[test]
    fn daemon_outage_keeps_restart_guidance_without_raw_details() {
        let now = Instant::now();
        for (detail, expected) in [
            (
                "Backend example parse error QZ-47",
                "Could not reach the VOW daemon.",
            ),
            (
                ipc::PROTOCOL_MISMATCH,
                "The VOW service is using a different version. Restart it in Settings.",
            ),
        ] {
            let mut app = App::new();
            let mut daemon = DaemonStatus::default();
            let failure =
                || ipc::Update::Status(Err(io::Error::new(io::ErrorKind::InvalidData, detail)));
            daemon.tick(&mut app, Some(true), true, vec![failure()], now);
            let deadline = now + DAEMON_STATUS_GRACE;
            daemon.tick(&mut app, Some(true), true, vec![failure()], deadline);
            assert!(app.visible_notice().is_none());
            assert!(
                daemon
                    .tick(
                        &mut app,
                        Some(true),
                        false,
                        vec![],
                        deadline + UI_POLL_INTERVAL,
                    )
                    .0
            );
            assert!(matches!(app.visible_notice(), Some(Notice::Error(text)) if text == expected));
        }
    }

    #[test]
    fn action_error_survives_poll_recovery_and_real_stop_detaches_immediately() {
        let now = Instant::now();
        let mut app = App::new();
        let mut daemon = DaemonStatus::default();
        let snapshot = connected_snapshot();
        daemon.update(&mut app, ipc::Update::Status(Ok(snapshot.clone())), now);
        daemon.update(&mut app, missed_status(), now);
        let action = app.capture_action(DaemonCommand::RefreshAudio);
        assert!(daemon.update(
            &mut app,
            ipc::Update::Action(action, Err(io::Error::other("Audio action failed."))),
            now,
        ));
        assert!(app.live.is_some());
        daemon.update(&mut app, ipc::Update::Status(Ok(snapshot)), now);
        assert!(
            matches!(app.visible_notice(), Some(Notice::Error(text)) if text == "Audio action failed.")
        );

        daemon.update(&mut app, missed_status(), now);
        assert!(daemon.stopped(&mut app));
        assert!(app.live.is_none());
        assert!(!daemon.show_outage(&mut app, false));
    }
}
