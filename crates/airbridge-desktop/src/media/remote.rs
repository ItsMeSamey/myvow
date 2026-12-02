use super::remote_artwork::{ArtworkCache, Source};
use airbridge_core::{MediaAction, MediaPlayback, MediaPlayer, MediaSeek, Session};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io,
    net::Shutdown,
    os::{
        fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::net::UnixDatagram,
    },
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

/// Monitor raw playback and remember which players have played on this receive route.
#[derive(Default)]
pub(crate) struct Presentation {
    active: HashSet<u32>,
    signal_packets: u64,
    frames: u64,
    last_signal: Option<Instant>,
    last_render: Option<Instant>,
    named_playback: bool,
    pause_tail_until: Option<Instant>,
}

impl Presentation {
    pub(crate) fn select(
        &mut self,
        now: Instant,
        receiving: bool,
        signals: u64,
        frames: u64,
        players: &[MediaPlayer],
    ) -> (Vec<MediaPlayer>, bool, bool) {
        let new_signal = signals > self.signal_packets;
        let new_frames = frames > self.frames;
        self.signal_packets = signals;
        self.frames = frames;
        if !receiving {
            self.active.clear();
            self.last_signal = None;
            self.last_render = None;
            self.named_playback = false;
            self.pause_tail_until = None;
            return (Vec::new(), false, false);
        }
        self.active.retain(|id| {
            players
                .iter()
                .any(|p| p.id == *id && p.playback == MediaPlayback::Paused)
        });
        let named = players.iter().any(|p| p.playback == MediaPlayback::Playing);
        self.active.extend(
            players
                .iter()
                .filter(|p| p.playback == MediaPlayback::Playing)
                .map(|p| p.id),
        );
        let selected = players
            .iter()
            .filter(|p| self.active.contains(&p.id))
            .cloned()
            .collect();
        if self.named_playback && !named {
            // A delayed render of the just-paused source is still the same playback.
            self.pause_tail_until = Some(now + Duration::from_millis(400));
        }
        self.named_playback = named;
        if new_signal {
            self.last_signal = Some(now);
        }
        if new_frames {
            self.last_render = Some(now);
        }
        let recent = |at: Option<Instant>| {
            at.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(2))
        };
        let pcm = recent(self.last_signal) && recent(self.last_render);
        let generic = pcm
            && !named
            && self.pause_tail_until.is_none_or(|until| {
                self.last_signal.is_some_and(|at| at >= until)
                    && self.last_render.is_some_and(|at| at >= until)
            });
        (selected, generic, pcm)
    }
}

pub(crate) struct RemotePlayers {
    helper: Option<Helper>,
    retry: Option<Instant>,
    artwork_owner: u64,
}

impl Default for RemotePlayers {
    fn default() -> Self {
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        Self {
            helper: None,
            retry: None,
            artwork_owner: NEXT_OWNER.fetch_add(1, Ordering::Relaxed),
        }
    }
}

fn artwork_leases(states: &[Value]) -> Vec<String> {
    states
        .iter()
        .filter_map(|state| state["art"].as_str().map(str::to_owned))
        .collect()
}

struct Helper {
    child: Child,
    channel: UnixDatagram,
    last: Vec<Value>,
    sent: Instant,
}

impl Drop for RemotePlayers {
    fn drop(&mut self) {
        self.stop_helper();
    }
}

impl Helper {
    fn open() -> io::Result<Self> {
        // Atomic snapshots and EOF on abrupt daemon exit.
        let mut fds = [-1; 2];
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let channel = unsafe { UnixDatagram::from_raw_fd(fds[0]) };
        let input = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        channel.set_nonblocking(true)?;
        let child = Command::new(std::env::current_exe()?)
            .arg("--desktop-media-session")
            .stdin(input)
            .stdout(Stdio::null())
            .spawn()?;
        Ok(Self {
            child,
            channel,
            last: Vec::new(),
            sent: Instant::now(),
        })
    }
}

#[derive(Deserialize)]
struct CommandRequest {
    id: u32,
    action: MediaAction,
    track: String,
    position_ms: Option<u64>,
}

fn track(player: &MediaPlayer) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    player.id.hash(&mut hash);
    player.title.hash(&mut hash);
    player.artist.hash(&mut hash);
    player.seek_token.hash(&mut hash);
    format!("/org/mpris/MediaPlayer2/track/t{:x}", hash.finish())
}

impl RemotePlayers {
    pub(crate) fn command_socket(&self) -> Option<BorrowedFd<'_>> {
        self.helper.as_ref().map(|helper| helper.channel.as_fd())
    }

    fn helper_exited(&mut self) {
        self.stop_helper();
        self.retry = Some(Instant::now() + Duration::from_secs(10));
    }

    pub(crate) fn dispatch(&mut self, session: &Session, players: &[MediaPlayer]) {
        let Some(helper) = &self.helper else { return };
        let mut buf = [0; 512];
        for _ in 0..32 {
            let n = match helper.channel.recv(&mut buf) {
                Ok(0) => {
                    self.helper_exited();
                    return;
                }
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.helper_exited();
                    return;
                }
            };
            let Ok(req) = serde_json::from_slice::<CommandRequest>(&buf[..n]) else {
                continue;
            };
            if !helper
                .last
                .iter()
                .any(|shown| shown["id"] == req.id && shown["track"] == req.track)
            {
                continue;
            }
            let Some(player) = players.iter().find(|p| {
                p.id == req.id
                    && matches!(p.playback, MediaPlayback::Playing | MediaPlayback::Paused)
                    && p.supports(req.action)
                    && track(p) == req.track
            }) else {
                continue;
            };
            if req.action == MediaAction::SeekTo {
                if let (Some(track_token), Some(position_ms)) = (player.seek_token, req.position_ms)
                {
                    let _ = session.request_media_seek(
                        player.id,
                        MediaSeek {
                            track_token,
                            position_ms,
                        },
                    );
                }
            } else {
                let _ = session.request_media_action(player.id, req.action);
            }
        }
    }

    fn stop_helper(&mut self) {
        let Some(mut helper) = self.helper.take() else {
            return;
        };
        // EOF lets the helper withdraw the notification, even when the daemon exits.
        let _ = helper.channel.shutdown(Shutdown::Write);
        if matches!(helper.child.try_wait(), Ok(Some(_))) {
            return;
        }
        // A stalled notification server must never stall the daemon's link loop.
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while matches!(helper.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if !matches!(helper.child.try_wait(), Ok(Some(_))) {
                let _ = helper.child.kill();
                let _ = helper.child.wait();
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn helper_retry(&mut self) -> &mut Option<Instant> {
        &mut self.retry
    }

    pub(crate) fn update(
        &mut self,
        session: &Session,
        artwork: &mut ArtworkCache,
        players: &[MediaPlayer],
        pcm_peer: Option<&str>,
        audio_peer: Option<&str>,
    ) {
        if players.is_empty() && pcm_peer.is_none() {
            self.stop_helper();
            self.retry = None;
            artwork.update(Vec::new(), Vec::new());
            return;
        }
        let now = Instant::now();
        if self
            .helper
            .as_mut()
            .is_some_and(|h| !matches!(h.child.try_wait(), Ok(None)))
        {
            self.helper_exited();
        }
        if self.helper.is_none() && self.retry.is_none_or(|at| now >= at) {
            self.helper = Helper::open().ok();
            self.retry = Some(now + Duration::from_secs(10));
        }
        let Some(helper) = &mut self.helper else {
            artwork.update(Vec::new(), Vec::new());
            return;
        };
        let sources = players
            .iter()
            .filter_map(|player| {
                session
                    .remote_media_artwork(player)
                    .map(|bytes| Source::new(self.artwork_owner, player, bytes))
            })
            .collect();
        artwork.update(sources, artwork_leases(&helper.last));
        let mut states = Vec::with_capacity(players.len());
        for p in players {
            let mut state = json!(p);
            state["track"] = json!(track(p));
            state["absolute_seek"] = json!(p.supports(MediaAction::SeekTo));
            state["art"] = json!(artwork.uri(self.artwork_owner, p));
            states.push(state);
        }
        if let Some(peer) = pcm_peer {
            states.push(json!({"id":0,"name":peer,"title":format!("Audio from {peer}"),"playback":"Playing","track":"/org/mpris/MediaPlayer2/track/audio","art":null,"duration_ms":null,"position_ms":null,"can_play":false,"can_pause":false,"can_next":false,"can_previous":false,"absolute_seek":false}));
        }
        for state in &mut states {
            state["audio_peer"] = json!(audio_peer);
        }
        let position_only = states.len() == helper.last.len()
            && states.iter().zip(&helper.last).all(|(a, b)| {
                a.as_object().is_some_and(|props| {
                    props
                        .iter()
                        .all(|(k, v)| k == "position_ms" || b.get(k) == Some(v))
                })
            });
        if states != helper.last
            && (!position_only || helper.sent.elapsed() >= Duration::from_secs(1))
        {
            if helper
                .channel
                .send(&serde_json::to_vec(&states).expect("JSON values serialize"))
                .is_ok()
            {
                helper.last = states;
                helper.sent = now;
                // A failed send leaves the previous snapshot visible, so its
                // file leases are released only after the replacement is sent.
                artwork.set_leases(artwork_leases(&helper.last));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_players_do_not_mask_received_pcm_and_pause_preserves_an_active_player() {
        let mut player: MediaPlayer = serde_json::from_value(json!({
            "id": 1, "name": "Music", "title": "Song", "artist": null, "playback": "Paused",
            "can_play": true, "can_pause": true, "can_previous": false, "can_next": false,
            "can_seek_backward": false, "can_seek_forward": false, "can_rewind": false,
            "can_fast_forward": false, "position_ms": null, "duration_ms": null, "seek_token": null
        }))
        .unwrap();
        let initial_track = track(&player);
        player.artist = Some("Another artist".to_owned());
        assert_ne!(initial_track, track(&player));
        let start = Instant::now();
        let mut presentation = Presentation::default();
        let mut check = |ms, receiving, packets, frames, state, expected| {
            player.playback = state;
            let (players, generic, pcm) = presentation.select(
                start + Duration::from_millis(ms),
                receiving,
                packets,
                frames,
                std::slice::from_ref(&player),
            );
            assert_eq!((players.len(), generic, pcm), expected);
        };
        use MediaPlayback::{Paused, Playing};
        check(0, true, 0, 100, Paused, (0, false, false));
        check(10, true, 1, 120, Paused, (0, true, true));
        check(20, true, 1, 120, Playing, (1, false, true));
        check(2050, true, 1, 500, Playing, (1, false, false));
        check(2100, true, 2, 510, Paused, (1, false, true));
        check(2800, true, 3, 520, Paused, (1, true, true));
        check(5000, true, 3, 530, Paused, (1, false, false));
        check(5010, false, 3, 530, Paused, (0, false, false));
        check(5020, true, 3, 530, Paused, (0, false, false));
    }
}
