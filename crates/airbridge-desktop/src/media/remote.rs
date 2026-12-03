use super::{
    remote_artwork::{ArtworkCache, Source},
    remote_helper::HelperLifecycle,
};
use airbridge_core::{MediaAction, MediaPlayback, MediaPlayer, MediaSeek, Session};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io,
    net::Shutdown,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixDatagram,
    },
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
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
    #[cfg(test)]
    retry: Option<Instant>,
    artwork_owner: u64,
}

impl Default for RemotePlayers {
    fn default() -> Self {
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        Self {
            helper: None,
            #[cfg(test)]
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
    channel: Arc<UnixDatagram>,
    last: Vec<Value>,
    sent: Instant,
}

impl Drop for RemotePlayers {
    fn drop(&mut self) {
        self.stop_helper();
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

    fn helper_exited(&mut self, lifecycle: &mut HelperLifecycle) {
        if let Some(helper) = &self.helper {
            lifecycle.invalidate(self.artwork_owner, &helper.channel);
        }
        self.stop_helper();
    }

    pub(crate) fn dispatch(
        &mut self,
        session: &Session,
        lifecycle: &mut HelperLifecycle,
        expected_revision: u64,
        players: &[MediaPlayer],
    ) {
        let Some(helper) = &self.helper else { return };
        let mut buf = [0; 512];
        for _ in 0..32 {
            if !lifecycle.is_current(self.artwork_owner, &helper.channel) {
                self.stop_helper();
                return;
            }
            let n = match helper.channel.recv(&mut buf) {
                Ok(0) => {
                    self.helper_exited(lifecycle);
                    return;
                }
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.helper_exited(lifecycle);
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
                    let _ = session.request_media_seek_for_revision(
                        expected_revision,
                        player.id,
                        MediaSeek {
                            track_token,
                            position_ms,
                        },
                    );
                }
            } else {
                let _ = session.request_media_action_for_revision(
                    expected_revision, player.id, req.action,
                );
            }
        }
    }

    fn stop_helper(&mut self) {
        if let Some(helper) = self.helper.take() {
            // Request withdrawal immediately. The Engine lifecycle worker owns
            // process termination and reaping; this never starts a reaper thread.
            let _ = helper.channel.shutdown(Shutdown::Write);
        }
    }

    #[cfg(test)]
    pub(crate) fn helper_retry(&mut self) -> &mut Option<Instant> {
        &mut self.retry
    }

    pub(crate) fn update(
        &mut self,
        session: &Session,
        artwork: &mut ArtworkCache,
        lifecycle: &mut HelperLifecycle,
        players: &[MediaPlayer],
        pcm_peer: Option<&str>,
        audio_peer: Option<&str>,
    ) {
        if players.is_empty() && pcm_peer.is_none() {
            self.stop_helper();
            lifecycle.request(None);
            #[cfg(test)]
            {
                self.retry = None;
            }
            artwork.update(Vec::new(), Vec::new());
            return;
        }
        let now = Instant::now();
        #[cfg(test)]
        if self.retry.is_some_and(|until| now < until) {
            lifecycle.request(None);
            self.stop_helper();
            artwork.update(Vec::new(), Vec::new());
            return;
        }
        let channel = lifecycle.request(Some(self.artwork_owner));
        let unchanged = self
            .helper
            .as_ref()
            .zip(channel.as_ref())
            .is_some_and(|(helper, channel)| Arc::ptr_eq(&helper.channel, channel));
        if !unchanged {
            self.stop_helper();
            self.helper = channel.map(|channel| Helper {
                channel,
                last: Vec::new(),
                sent: now,
            });
        }
        let sources = players
            .iter()
            .filter_map(|player| {
                session
                    .remote_media_artwork(player)
                    .map(|bytes| Source::new(self.artwork_owner, player, bytes))
            })
            .collect();
        let leases = self
            .helper
            .as_ref()
            .map_or_else(Vec::new, |helper| artwork_leases(&helper.last));
        artwork.update(sources, leases);
        let Some(helper) = &mut self.helper else { return };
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
