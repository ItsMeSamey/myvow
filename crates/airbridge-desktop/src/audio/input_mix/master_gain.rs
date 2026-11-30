use libpulse_binding::{
    channelmap::Position,
    context::introspect::{SinkInfo, SourceInfo},
    def::SinkFlagSet,
    volume::{Volume, VolumeLinear},
};

const UNITY: [f64; 2] = [1.0; 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Server {
    Pulse,
    PipeWire,
    Other,
}

impl Server {
    fn from_name(name: &str) -> Self {
        if name.eq_ignore_ascii_case("pulseaudio") {
            Self::Pulse
        } else if name
            .strip_prefix("PulseAudio (on PipeWire ")
            .and_then(|version| version.strip_suffix(')'))
            .is_some_and(|v| !v.is_empty())
        {
            Self::PipeWire
        } else {
            Self::Other
        }
    }
}

pub(super) fn is_pipewire(name: &str) -> bool {
    Server::from_name(name) == Server::PipeWire
}

fn stereo_gain(positions: &[Position], volumes: &[Volume]) -> [f64; 2] {
    let Some(first) = volumes.first() else {
        return UNITY;
    };
    if positions.len() != volumes.len() || volumes.iter().any(|v| !v.is_valid()) {
        return UNITY;
    }
    let linear = |v: Volume| VolumeLinear::from(v).0;
    // Uniform gain commutes with any downmix. Unequal surround/AUX gains
    // cannot be recovered once the recorder has delivered stereo.
    if volumes.iter().all(|v| v == first) {
        return [linear(*first); 2];
    }
    match positions {
        [Position::FrontLeft, Position::FrontRight] => [linear(volumes[0]), linear(volumes[1])],
        [Position::FrontRight, Position::FrontLeft] => [linear(volumes[1]), linear(volumes[0])],
        _ => UNITY,
    }
}

fn sink_gain(
    server: Server,
    driver: Option<&str>,
    flags: SinkFlagSet,
    muted: bool,
    positions: &[Position],
    volumes: &[Volume],
) -> [f64; 2] {
    // PipeWire exposes its startup monitor.channel-volumes property but can
    // change the actual SPA setting at runtime. SinkInfo cannot prove its state.
    if server != Server::Pulse {
        return UNITY;
    }
    // Native Pulse mirrors sink mute into the renderer, including on ALSA.
    if muted {
        return [0.0; 2];
    }
    // The null sink uses its own software gain. Shared filter sinks can
    // inherit a master's flat volume without advertising FLAT_VOLUME themselves.
    if driver == Some("module-null-sink.c")
        && flags.contains(SinkFlagSet::DECIBEL_VOLUME)
        && !flags.intersects(SinkFlagSet::HW_VOLUME_CTRL | SinkFlagSet::FLAT_VOLUME)
    {
        stereo_gain(positions, volumes)
    } else {
        UNITY
    }
}

pub(super) fn for_sink(server_name: &str, sink: &SinkInfo<'_>) -> [f64; 2] {
    sink_gain(
        Server::from_name(server_name),
        sink.driver.as_deref(),
        sink.flags,
        sink.mute,
        sink.channel_map.get(),
        sink.volume.get(),
    )
}

fn monitor_gain(
    server: Server,
    muted: bool,
    positions: &[Position],
    volumes: &[Volume],
) -> [f64; 2] {
    // Native Pulse applies its monitor-source controls to direct recordings.
    // PipeWire direct recordings bypass the sink node and its monitor controls.
    if server != Server::PipeWire {
        return UNITY;
    }
    if muted {
        [0.0; 2]
    } else {
        stereo_gain(positions, volumes)
    }
}

pub(super) fn for_monitor(server_name: &str, monitor: &SourceInfo<'_>) -> [f64; 2] {
    if monitor.monitor_of_sink.is_none() {
        return UNITY;
    }
    monitor_gain(
        Server::from_name(server_name),
        monitor.mute,
        monitor.channel_map.get(),
        monitor.volume.get(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use Position::{FrontLeft, FrontRight, RearLeft};

    const NULL_DRIVER: Option<&str> = Some("module-null-sink.c");
    const STEREO: [Position; 2] = [FrontLeft, FrontRight];
    const HALF: Volume = Volume(Volume::NORMAL.0 / 2);
    const VOLUMES: [Volume; 2] = [HALF, Volume::NORMAL];

    #[test]
    fn software_gain_uses_the_pulse_law_and_channel_positions() {
        assert_eq!(stereo_gain(&STEREO, &VOLUMES), [0.125, 1.0]);
        assert_eq!(
            stereo_gain(&[FrontRight, FrontLeft], &VOLUMES),
            [1.0, 0.125]
        );
        assert_eq!(stereo_gain(&[Position::Mono], &[HALF]), [0.125; 2]);
        assert_eq!(
            stereo_gain(&[FrontRight, RearLeft, FrontLeft], &[HALF; 3]),
            [0.125; 2]
        );
        assert_eq!(
            stereo_gain(
                &[FrontRight, RearLeft, FrontLeft],
                &[HALF, Volume::MUTED, HALF]
            ),
            UNITY
        );
        assert_eq!(stereo_gain(&STEREO, &[Volume::INVALID, HALF]), UNITY);
        assert_eq!(stereo_gain(&STEREO, &[HALF]), UNITY);
    }

    #[test]
    fn native_hardware_and_flat_volume_are_not_applied_as_software_gain() {
        let db = SinkFlagSet::DECIBEL_VOLUME;
        let apply =
            |flags, muted| sink_gain(Server::Pulse, NULL_DRIVER, flags, muted, &STEREO, &VOLUMES);
        assert_eq!(apply(db, false), [0.125, 1.0]);
        for flags in [
            db | SinkFlagSet::HW_VOLUME_CTRL,
            db | SinkFlagSet::FLAT_VOLUME,
            SinkFlagSet::empty(),
        ] {
            assert_eq!(apply(flags, false), UNITY);
            assert_eq!(apply(flags, true), [0.0; 2]);
        }
    }

    #[test]
    fn shared_or_unknown_native_drivers_do_not_apply_reference_volume() {
        for driver in [
            Some("module-remap-sink.c"),
            Some("module-alsa-card.c"),
            Some("module-null-sink"),
            None,
        ] {
            let apply = |muted| {
                sink_gain(
                    Server::Pulse,
                    driver,
                    SinkFlagSet::DECIBEL_VOLUME,
                    muted,
                    &STEREO,
                    &VOLUMES,
                )
            };
            assert_eq!(apply(false), UNITY);
            assert_eq!(apply(true), [0.0; 2]);
        }
    }

    #[test]
    fn only_the_independent_pipewire_monitor_gain_is_applied() {
        let db = SinkFlagSet::DECIBEL_VOLUME;
        // A PA-visible true, false, or absent creation hint can all describe
        // a different live PipeWire node setting. No such hint drives gain.
        for muted in [false, true] {
            assert_eq!(
                sink_gain(Server::PipeWire, NULL_DRIVER, db, muted, &STEREO, &VOLUMES),
                UNITY
            );
            assert_eq!(
                sink_gain(Server::Other, NULL_DRIVER, db, muted, &STEREO, &VOLUMES),
                UNITY
            );
            assert_eq!(monitor_gain(Server::Pulse, muted, &STEREO, &VOLUMES), UNITY);
            assert_eq!(monitor_gain(Server::Other, muted, &STEREO, &VOLUMES), UNITY);
        }
        assert_eq!(
            monitor_gain(Server::PipeWire, true, &STEREO, &VOLUMES),
            [0.0; 2]
        );
        assert_eq!(
            monitor_gain(Server::PipeWire, false, &STEREO, &VOLUMES),
            [0.125, 1.0]
        );
        assert_eq!(
            Server::from_name("PulseAudio (on PipeWire 1.4.2)"),
            Server::PipeWire
        );
        assert_eq!(Server::from_name("pulseaudio"), Server::Pulse);
        assert_eq!(
            Server::from_name("Other PipeWire-compatible server"),
            Server::Other
        );
    }
}
