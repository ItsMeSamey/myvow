use std::collections::{BTreeMap, BTreeSet};

/// Global IDs can be reused. The serial identifies this lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct NativeObject {
    pub(super) id: u32,
    pub(super) serial: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeKind {
    Program,
    Sink,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Output,
    Input,
    ControlOutput,
    ControlInput,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Global {
    Node {
        serial: Option<u64>,
        kind: NodeKind,
    },
    Port {
        serial: Option<u64>,
        node: Option<u32>,
        direction: Direction,
        channel: Option<Box<str>>,
    },
    Link {
        serial: Option<u64>,
        from: Option<u32>,
        output_port: Option<u32>,
        to: Option<u32>,
        input_port: Option<u32>,
    },
}

impl Global {
    fn references(&self) -> [Option<u32>; 4] {
        match self {
            Self::Node { .. } => [None; 4],
            Self::Port { node, .. } => [*node, None, None, None],
            Self::Link {
                from,
                output_port,
                to,
                input_port,
                ..
            } => [*from, *output_port, *to, *input_port],
        }
    }
}
#[derive(Default, PartialEq, Eq)]
struct Coverage {
    program_serial: u64,
    channels: usize,
    // Each sink in this set receives every output audio port of the program.
    sinks: BTreeSet<NativeObject>,
}

#[derive(Default)]
pub(super) struct Graph {
    globals: BTreeMap<u32, Global>,
    output_counts: BTreeMap<u32, u32>,
    unresolved: BTreeSet<u32>,
    coverage: BTreeMap<u32, Coverage>,
    render_links: BTreeMap<u32, (u64, BTreeSet<NativeObject>)>,
    changed: BTreeMap<NativeObject, BTreeSet<u32>>,
    // A complete route elsewhere is stronger evidence than a temporary loss
    // of selected-channel coverage. Keep it through away-and-back callbacks.
    observed_render_sinks: BTreeMap<NativeObject, BTreeSet<NativeObject>>,
}

impl Graph {
    pub(super) fn node(&mut self, id: u32, serial: Option<u64>, media_class: Option<&str>) {
        let kind = match media_class {
            Some("Stream/Output/Audio") => NodeKind::Program,
            Some("Audio/Sink" | "Audio/Duplex") => NodeKind::Sink,
            _ => NodeKind::Other,
        };
        self.insert(id, Global::Node { serial, kind });
    }

    /// The Pulse stream format may be remixed before it reaches the native
    /// graph. Only a bound node's count describes the complete set of ports.
    pub(super) fn port_count(&mut self, id: u32, serial: Option<u64>, count: Option<u32>) {
        if !matches!(self.globals.get(&id), Some(Global::Node {
            kind: NodeKind::Program, serial: Some(current),
        }) if *current != 0 && serial == Some(*current))
        {
            return;
        }
        let previous = match count {
            Some(count) => self.output_counts.insert(id, count),
            None => self.output_counts.remove(&id),
        };
        if previous != count {
            self.refresh(BTreeSet::from([id]));
        }
    }

    pub(super) fn port(
        &mut self,
        id: u32,
        serial: Option<u64>,
        node: Option<u32>,
        direction: Option<&str>,
        channel: Option<&str>,
        control: Option<bool>,
    ) {
        let direction = match (control, direction) {
            (Some(true), Some("notify" | "out")) => Direction::ControlOutput,
            (Some(true), Some("control" | "in")) => Direction::ControlInput,
            (Some(false), Some("out")) => Direction::Output,
            (Some(false), Some("in")) => Direction::Input,
            _ => Direction::Unknown,
        };
        self.insert(
            id,
            Global::Port {
                serial,
                node,
                direction,
                channel: channel.map(Into::into),
            },
        );
    }

    pub(super) fn link(
        &mut self,
        id: u32,
        serial: Option<u64>,
        from: Option<u32>,
        output_port: Option<u32>,
        to: Option<u32>,
        input_port: Option<u32>,
    ) {
        self.insert(
            id,
            Global::Link {
                serial,
                from,
                output_port,
                to,
                input_port,
            },
        );
    }

    fn program_sinks(
        &self,
        program: NativeObject,
        channels: u8,
    ) -> Option<&BTreeSet<NativeObject>> {
        self.coverage
            .get(&program.id)
            .filter(|route| channels > 0 && route.program_serial == program.serial)
            .map(|route| &route.sinks)
    }

    pub(super) fn is_member(
        &self,
        program: NativeObject,
        sink: NativeObject,
        pulse_channels: u8,
    ) -> bool {
        self.program_sinks(program, pulse_channels)
            .is_some_and(|sinks| sinks.contains(&sink))
    }

    /// A single positioned channel can keep the standby handoff waiting while
    /// the other links are announced. Only `is_member` proves full coverage.
    pub(super) fn has_render_link(&self, program: NativeObject, sink: NativeObject) -> bool {
        self.render_links
            .get(&program.id)
            .is_some_and(|(serial, sinks)| *serial == program.serial && sinks.contains(&sink))
    }

    /// PipeWire-Pulse reports the first linked render sink's serial when it
    /// opens a direct program recording. A second fully mapped sink can still
    /// be the user's selected output. Both must belong to this same program.
    pub(super) fn member_at_reported_sink(
        &self,
        program: NativeObject,
        selected: NativeObject,
        channels: u8,
        returned_index: u32,
    ) -> bool {
        returned_index != u32::MAX
            && self.program_sinks(program, channels).is_some_and(|sinks| {
                sinks.contains(&selected)
                    && sinks.iter().any(|other| {
                        *other != selected && other.serial == u64::from(returned_index)
                    })
            })
    }

    /// Includes loss and restoration between two audio callbacks. A capture
    /// tap's own links leave the program's render coverage unchanged.
    pub(super) fn take_changes(&mut self, sink: NativeObject) -> BTreeSet<u32> {
        std::mem::take(&mut self.changed)
            .remove(&sink)
            .unwrap_or_default()
    }

    /// Return exact program lifetimes observed rendering completely somewhere
    /// while having no render link to this selected output. Partial relinks,
    /// missing format information and capture-tap links alone cannot prove it.
    pub(super) fn take_departures(&mut self, sink: NativeObject) -> BTreeSet<NativeObject> {
        let mut departed: BTreeSet<_> = std::mem::take(&mut self.observed_render_sinks)
            .into_iter()
            .filter_map(|(program, sinks)| (!sinks.contains(&sink)).then_some(program))
            .collect();
        // This is called only after the graph's completed checkpoint. Partial
        // selected coverage may be transient during callbacks, but a settled
        // complete alternate route cannot certify this selected output.
        departed.extend(self.coverage.iter().filter_map(|(&id, route)| {
            (!route.sinks.is_empty() && !route.sinks.contains(&sink))
                .then_some(NativeObject { id, serial: route.program_serial })
        }));
        departed
    }

    fn insert(&mut self, id: u32, object: Global) {
        if let Some(old) = self.globals.get(&id) {
            if old == &object {
                return;
            }
            // Replacing a global retires the links that used its old identity,
            // including reuse with identical port or endpoint numbers.
            self.remove(id);
        }
        self.unresolved.remove(&id);
        self.unresolved.extend(
            object
                .references()
                .into_iter()
                .flatten()
                .filter(|other| *other != id && !self.globals.contains_key(other)),
        );
        self.globals.insert(id, object);
        let affected = self.affected(id);
        self.refresh(affected);
    }

    fn port_owner(&self, port: Option<u32>) -> Option<u32> {
        match self.globals.get(&port?) {
            Some(Global::Port { node, .. }) => *node,
            _ => None,
        }
    }

    fn sink(&self, id: Option<u32>) -> Option<NativeObject> {
        let id = id?;
        match self.globals.get(&id) {
            Some(Global::Node {
                kind: NodeKind::Sink,
                serial: Some(serial),
            }) if *serial > 0 => Some(NativeObject {
                id,
                serial: *serial,
            }),
            _ => None,
        }
    }

    fn affected(&self, id: u32) -> BTreeSet<u32> {
        let mut sources = BTreeSet::from([id]);
        sources.extend(self.port_owner(Some(id)));
        for (&key, object) in &self.globals {
            if let Global::Link {
                from, output_port, ..
            } = object
            {
                if key == id || object.references().contains(&Some(id)) {
                    sources.extend(*from);
                    sources.extend(self.port_owner(*output_port));
                }
            }
        }
        sources
    }

    pub(super) fn remove(&mut self, id: u32) {
        if !self.globals.contains_key(&id) && !self.unresolved.remove(&id) {
            return;
        }
        self.output_counts.remove(&id);
        let affected = self.affected(id);
        let ports: BTreeSet<_> = self
            .globals
            .iter()
            .filter_map(|(&key, object)| {
                matches!(object, Global::Port { node: Some(node), .. } if *node == id)
                    .then_some(key)
            })
            .collect();
        self.globals.retain(|key, object| {
            if *key == id || ports.contains(key) {
                return false;
            }
            match object {
                Global::Link {
                    from,
                    output_port,
                    to,
                    input_port,
                    ..
                } => {
                    ![*from, *output_port, *to, *input_port].contains(&Some(id))
                        && ![output_port, input_port]
                            .into_iter()
                            .flatten()
                            .any(|p| ports.contains(p))
                }
                _ => true,
            }
        });
        if !self.unresolved.is_empty() {
            self.unresolved.retain(|unseen| {
                self.globals
                    .values()
                    .any(|g| g.references().contains(&Some(*unseen)))
            });
        }
        self.refresh(affected);
    }

    fn audio_port_on(&self, id: u32, owner: u32, direction: Direction) -> bool {
        matches!(self.globals.get(&id), Some(Global::Port {
            serial: Some(serial), node: Some(node), direction: actual, channel: Some(channel)
        }) if *serial > 0 && *node == owner && *actual == direction && positioned(channel))
    }

    fn refresh_render_links(&mut self, program: u32) {
        self.render_links.remove(&program);
        let Some(Global::Node {
            serial: Some(serial),
            kind: NodeKind::Program,
        }) = self.globals.get(&program)
        else {
            return;
        };
        if *serial == 0 {
            return;
        }
        let sinks: BTreeSet<_> = self
            .globals
            .values()
            .filter_map(|object| {
                let Global::Link {
                    serial: Some(link_serial),
                    from: Some(from),
                    output_port: Some(out),
                    to: Some(to),
                    input_port: Some(input),
                } = object
                else {
                    return None;
                };
                if *link_serial == 0
                    || *from != program
                    || !self.audio_port_on(*out, program, Direction::Output)
                    || !self.audio_port_on(*input, *to, Direction::Input)
                {
                    return None;
                }
                self.sink(Some(*to))
            })
            .collect();
        if !sinks.is_empty() {
            self.render_links.insert(program, (*serial, sinks));
        }
    }

    fn refresh(&mut self, sources: BTreeSet<u32>) {
        for id in sources {
            self.refresh_render_links(id);
            let before = self.coverage.remove(&id).unwrap_or_default();
            let after = self.coverage_for(id);
            if !after.sinks.is_empty() {
                if let Some((serial, sinks)) = self.render_links.get(&id) {
                    let program = NativeObject { id, serial: *serial };
                    self.observed_render_sinks
                        .entry(program)
                        .and_modify(|seen| seen.retain(|sink| sinks.contains(sink)))
                        .or_insert_with(|| sinks.clone());
                }
            }
            let identity_or_channels =
                before.program_serial != after.program_serial || before.channels != after.channels;
            for sink in before.sinks.union(&after.sinks) {
                if identity_or_channels || before.sinks.contains(sink) != after.sinks.contains(sink)
                {
                    self.changed.entry(*sink).or_default().insert(id);
                }
            }
            if !after.sinks.is_empty() {
                self.coverage.insert(id, after);
            }
        }
    }

    fn coverage_for(&self, program: u32) -> Coverage {
        let Some(Global::Node {
            kind: NodeKind::Program,
            serial: Some(serial),
        }) = self.globals.get(&program)
        else {
            return Coverage::default();
        };
        if *serial == 0 {
            return Coverage::default();
        }

        let Some(&expected_outputs) = self.output_counts.get(&program) else {
            return Coverage::default();
        };
        let mut control_outputs = 0;
        let mut positions = BTreeSet::new();
        let mut outputs: BTreeMap<u32, (&str, BTreeSet<NativeObject>)> = BTreeMap::new();
        for (&id, object) in &self.globals {
            if let Global::Port {
                node: Some(owner),
                direction,
                serial,
                channel,
            } = object
            {
                if *owner != program {
                    continue;
                }
                match direction {
                    Direction::Output if serial.is_some_and(|s| s > 0) => {
                        let Some(position) = channel
                            .as_deref()
                            .filter(|s| positioned(s) && positions.insert(*s))
                        else {
                            return Coverage::default();
                        };
                        outputs.insert(id, (position, BTreeSet::new()));
                    }
                    Direction::ControlOutput if serial.is_some_and(|s| s > 0) => {
                        control_outputs += 1
                    }
                    Direction::Input | Direction::ControlInput => {}
                    // Unclassified or unpositioned ports cannot prove a direct render route.
                    _ => return Coverage::default(),
                }
            }
        }
        if outputs.is_empty() || expected_outputs as usize != outputs.len() + control_outputs {
            return Coverage::default();
        }
        let mut miswired = BTreeSet::new();
        for object in self.globals.values() {
            let Global::Link {
                serial: link_serial,
                from,
                output_port,
                to,
                input_port,
            } = object
            else {
                continue;
            };
            let output_owner = self.port_owner(*output_port);
            if *from != Some(program) && output_owner != Some(program) {
                continue;
            }
            let to_port = self.port_owner(*input_port);
            if to.is_none() && to_port.is_none() {
                return Coverage::default();
            }
            let declared_sink = self.sink(*to);
            let wired_sink = self.sink(to_port);
            if declared_sink.is_none() && wired_sink.is_none() {
                continue; // Shared program recorders are not render sinks.
            }
            if *from != Some(program)
                || output_owner != Some(program)
                || declared_sink != wired_sink
            {
                miswired.extend(declared_sink);
                miswired.extend(wired_sink);
                continue;
            }
            let Some(destination) = declared_sink else {
                continue;
            };
            let Some((position, destinations)) = output_port.and_then(|id| outputs.get_mut(&id))
            else {
                // Control output ports are already accounted for and carry no audio.
                if !matches!(
                    output_port.and_then(|id| self.globals.get(&id)),
                    Some(Global::Port {
                        direction: Direction::ControlOutput,
                        ..
                    })
                ) {
                    miswired.insert(destination);
                }
                continue;
            };
            let aligned = matches!(input_port.and_then(|port| self.globals.get(&port)), Some(Global::Port {
                serial: Some(port_serial), direction: Direction::Input, channel: Some(input_position), ..
            }) if *port_serial != 0 && input_position.as_ref() == *position);
            // Each positioned output must use exactly one matching input on this
            // sink. Copies on a different sink or a recording tap are separate.
            if !aligned || !link_serial.is_some_and(|s| s > 0) || !destinations.insert(destination)
            {
                miswired.insert(destination);
            }
        }
        let channels = outputs.len();
        let mut coverage = outputs.into_values().map(|(_, sinks)| sinks);
        let mut sinks = coverage.next().unwrap_or_default();
        for remaining in coverage {
            sinks.retain(|sink| remaining.contains(sink));
        }
        sinks.retain(|sink| !miswired.contains(sink));
        Coverage {
            program_serial: *serial,
            channels,
            sinks,
        }
    }
}

// PipeWire channel positions. Unknown or arbitrary labels cannot certify a
// sample-for-sample mapping between a program port and a speaker position.
fn positioned(name: &str) -> bool {
    match name {
        "MONO" | "FL" | "FR" | "FC" | "LFE" | "SL" | "SR" | "FLC" | "FRC" | "RC" | "RL" | "RR"
        | "TC" | "TFL" | "TFC" | "TFR" | "TRL" | "TRC" | "TRR" | "RLC" | "RRC" | "FLW" | "FRW"
        | "LFE2" | "FLH" | "FCH" | "FRH" | "TFLC" | "TFRC" | "TSL" | "TSR" | "LLFE" | "LLFR"
        | "RLFE" | "BC" | "BLC" | "BRC" => true,
        _ => name.strip_prefix("AUX").is_some_and(|n| {
            (n.len() == 1 || n.len() == 2 && !n.starts_with('0'))
                && n.bytes().all(|c| c.is_ascii_digit())
                && n.parse::<u8>().is_ok_and(|v| v < 64)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PROGRAM: u32 = 10;
    const OTHER: u32 = 20;
    const SINK: u32 = 40;
    const AWAY: u32 = 50;
    const TAP: u32 = 60;
    fn handle(id: u32) -> NativeObject {
        NativeObject {
            id,
            serial: 100 + u64::from(id),
        }
    }
    fn node(g: &mut Graph, id: u32, class: &str) {
        g.node(id, Some(handle(id).serial), Some(class));
        if class == "Stream/Output/Audio" {
            g.port_count(id, Some(handle(id).serial), Some(2));
        }
    }
    fn ports(g: &mut Graph, id: u32, dir: &str) {
        for (delta, channel) in [(1, "FL"), (2, "FR")] {
            g.port(
                id + delta,
                Some(handle(id + delta).serial),
                Some(id),
                Some(dir),
                Some(channel),
                Some(false),
            );
        }
    }
    fn wire(g: &mut Graph, link: u32, from: u32, to: u32, channel: u32) {
        g.link(
            link,
            Some(handle(link).serial),
            Some(from),
            Some(from + channel),
            Some(to),
            Some(to + channel),
        );
    }
    fn stereo() -> Graph {
        let mut g = Graph::default();
        for id in [PROGRAM, OTHER] {
            node(&mut g, id, "Stream/Output/Audio");
            ports(&mut g, id, "out");
        }
        for (id, class) in [
            (SINK, "Audio/Sink"),
            (AWAY, "Audio/Duplex"),
            (TAP, "Stream/Input/Audio"),
        ] {
            node(&mut g, id, class);
            ports(&mut g, id, "in");
        }
        for ch in 1..=2 {
            wire(&mut g, 100 + ch, PROGRAM, SINK, ch);
            wire(&mut g, 110 + ch, OTHER, SINK, ch);
            wire(&mut g, 120 + ch, PROGRAM, TAP, ch);
        }
        g.take_changes(handle(SINK));
        g
    }
    fn selected(g: &Graph, id: u32) -> bool {
        g.is_member(handle(id), handle(SINK), 2)
    }

    #[test]
    fn standby_observes_partial_render_without_authorizing_capture() {
        let mut g = stereo();
        let p = handle(PROGRAM);
        let s = handle(SINK);
        for channel in 1..=2 {
            wire(&mut g, 160 + channel, PROGRAM, AWAY, channel);
        }
        assert!(g.has_render_link(p, s) && g.has_render_link(p, handle(AWAY)));
        assert!(!g.has_render_link(p, handle(TAP)));
        g.remove(101);
        assert!(g.has_render_link(p, s));
        assert!(!g.is_member(p, s, 2));
        g.port_count(PROGRAM, Some(p.serial), None);
        assert!(g.has_render_link(p, s));
        g.remove(102);
        assert!(!g.has_render_link(p, s));
        wire(&mut g, 101, PROGRAM, SINK, 1);
        g.node(SINK, Some(999), Some("Audio/Sink"));
        assert!(!g.has_render_link(p, s));
        assert!(!g.has_render_link(
            p,
            NativeObject {
                id: SINK,
                serial: 999
            }
        ));
        assert!(g.has_render_link(p, handle(AWAY)));
        g.node(PROGRAM, Some(888), Some("Stream/Output/Audio"));
        assert!(!g.has_render_link(p, handle(AWAY)));
        assert!(!g.has_render_link(
            NativeObject {
                id: PROGRAM,
                serial: 888
            },
            handle(AWAY)
        ));
    }

    #[test]
    fn capture_tap_links_do_not_authorize_or_revoke_rendering() {
        let mut g = stereo();
        assert!(selected(&g, PROGRAM));
        assert!(selected(&g, OTHER));
        assert!(!g.is_member(handle(PROGRAM), handle(TAP), 2));
        g.remove(121);
        wire(&mut g, 121, PROGRAM, TAP, 1);
        assert!(g.take_changes(handle(SINK)).is_empty());
        for ch in 1..=2 {
            g.remove(100 + ch);
        }
        assert!(!selected(&g, PROGRAM));
        assert_eq!(g.take_changes(handle(SINK)), BTreeSet::from([PROGRAM]));
        assert!(selected(&g, OTHER));
    }

    #[test]
    fn away_and_return_between_dispatches_invalidates_only_moved_program() {
        let mut g = stereo();
        for ch in 1..=2 {
            g.remove(100 + ch);
            wire(&mut g, 100 + ch, PROGRAM, AWAY, ch);
        }
        assert!(!selected(&g, PROGRAM));
        assert!(g.is_member(handle(PROGRAM), handle(AWAY), 2));
        for ch in 1..=2 {
            g.remove(100 + ch);
            wire(&mut g, 100 + ch, PROGRAM, SINK, ch);
        }
        assert!(selected(&g, PROGRAM));
        assert!(selected(&g, OTHER));
        assert_eq!(g.take_changes(handle(SINK)), BTreeSet::from([PROGRAM]));
    }

    #[test]
    fn split_channel_is_rejected_and_render_fanout_is_harmless() {
        let mut g = stereo();
        wire(&mut g, 161, PROGRAM, AWAY, 1);
        wire(&mut g, 162, PROGRAM, AWAY, 2);
        assert!(selected(&g, PROGRAM));
        assert!(g.is_member(handle(PROGRAM), handle(AWAY), 2));
        g.remove(162);
        assert!(g.take_changes(handle(SINK)).is_empty());
        g.remove(101);
        assert!(!selected(&g, PROGRAM));
        assert!(!g.is_member(handle(PROGRAM), handle(AWAY), 2));
        assert_eq!(g.take_changes(handle(SINK)), BTreeSet::from([PROGRAM]));
    }

    #[test]
    fn missing_stereo_channel_cannot_qualify_as_mono() {
        let mut g = stereo();
        g.remove(PROGRAM + 2);
        assert!(!selected(&g, PROGRAM));
        assert!(!g.is_member(handle(PROGRAM), handle(SINK), 1));
        assert!(!g.is_member(handle(PROGRAM), handle(SINK), 0));
        ports(&mut g, PROGRAM, "out");
        assert!(!selected(&g, PROGRAM));
        wire(&mut g, 102, PROGRAM, SINK, 2);
        assert!(selected(&g, PROGRAM));
        assert_eq!(g.take_changes(handle(SINK)), BTreeSet::from([PROGRAM]));
    }

    #[test]
    fn missing_port_lifetimes_and_unclassifiable_outputs_fail_closed() {
        let mut g = stereo();
        g.port(13, Some(113), Some(PROGRAM), None, None, None);
        assert!(!selected(&g, PROGRAM));
        g.remove(13);
        g.port(
            13,
            Some(113),
            Some(PROGRAM),
            Some("notify"),
            None,
            Some(true),
        );
        assert!(!selected(&g, PROGRAM));
        g.port_count(PROGRAM, Some(handle(PROGRAM).serial), Some(3));
        assert!(selected(&g, PROGRAM));
        g.port(
            PROGRAM + 1,
            None,
            Some(PROGRAM),
            Some("out"),
            None,
            Some(false),
        );
        wire(&mut g, 101, PROGRAM, SINK, 1);
        assert!(!selected(&g, PROGRAM));
        g.port(
            PROGRAM + 1,
            Some(333),
            Some(PROGRAM),
            Some("out"),
            Some("FL"),
            Some(false),
        );
        assert!(!selected(&g, PROGRAM));
        wire(&mut g, 101, PROGRAM, SINK, 1);
        assert!(selected(&g, PROGRAM));
    }

    #[test]
    fn node_id_reuse_does_not_certify_new_node_with_old_ports_or_links() {
        let mut g = stereo();
        g.node(SINK, Some(1000), Some("Audio/Sink"));
        let current = NativeObject {
            id: SINK,
            serial: 1000,
        };
        assert!(!selected(&g, PROGRAM));
        assert!(!g.is_member(handle(PROGRAM), current, 2));
        ports(&mut g, SINK, "in");
        assert!(!g.is_member(handle(PROGRAM), current, 2));
        wire(&mut g, 101, PROGRAM, SINK, 1);
        wire(&mut g, 102, PROGRAM, SINK, 2);
        assert!(g.is_member(handle(PROGRAM), current, 2));
        assert!(!selected(&g, PROGRAM));
        g.node(PROGRAM, Some(1100), Some("Stream/Output/Audio"));
        assert!(!g.is_member(handle(PROGRAM), current, 2));
        assert!(!g.is_member(
            NativeObject {
                id: PROGRAM,
                serial: 1100
            },
            current,
            2
        ));
        assert_eq!(
            g.take_changes(handle(SINK)),
            BTreeSet::from([PROGRAM, OTHER])
        );
    }

    #[test]
    fn destination_port_must_belong_to_this_sink_and_be_an_input() {
        let mut g = stereo();
        g.link(
            102,
            Some(520),
            Some(PROGRAM),
            Some(PROGRAM + 2),
            Some(SINK),
            Some(AWAY + 2),
        );
        assert!(!selected(&g, PROGRAM));
        g.port(
            SINK + 2,
            Some(4444),
            Some(SINK),
            Some("out"),
            Some("FR"),
            Some(false),
        );
        wire(&mut g, 102, PROGRAM, SINK, 2);
        assert!(!selected(&g, PROGRAM));
        ports(&mut g, SINK, "in");
        assert!(!selected(&g, PROGRAM));
        wire(&mut g, 102, PROGRAM, SINK, 2);
        assert!(selected(&g, PROGRAM));
    }

    #[test]
    fn initial_links_can_precede_endpoints() {
        let mut g = Graph::default();
        wire(&mut g, 101, PROGRAM, SINK, 1);
        wire(&mut g, 102, PROGRAM, SINK, 2);
        ports(&mut g, PROGRAM, "out");
        ports(&mut g, SINK, "in");
        assert!(!selected(&g, PROGRAM));
        node(&mut g, PROGRAM, "Stream/Output/Audio");
        assert!(!selected(&g, PROGRAM));
        node(&mut g, SINK, "Audio/Duplex");
        assert!(selected(&g, PROGRAM));
        assert_eq!(g.take_changes(handle(SINK)), BTreeSet::from([PROGRAM]));
    }

    fn layout(positions: &[&str]) -> Graph {
        let mut g = Graph::default();
        g.node(
            PROGRAM,
            Some(handle(PROGRAM).serial),
            Some("Stream/Output/Audio"),
        );
        node(&mut g, SINK, "Audio/Sink");
        for (i, position) in positions.iter().enumerate() {
            let channel = (i + 1) as u32;
            for (owner, dir) in [(PROGRAM, "out"), (SINK, "in")] {
                g.port(
                    owner + channel,
                    Some(handle(owner + channel).serial),
                    Some(owner),
                    Some(dir),
                    Some(position),
                    Some(false),
                );
            }
            wire(&mut g, 100 + channel, PROGRAM, SINK, channel);
        }
        g
    }

    #[test]
    fn server_remix_uses_bound_native_port_count() {
        for (positions, pulse_channels) in [
            (&["MONO"][..], 1),
            (&["MONO"][..], 2),
            (&["FL", "FR"][..], 1),
            (&["FL", "FR"][..], 6),
            (&["FL", "FR", "FC", "LFE", "RL", "RR"][..], 2),
        ] {
            let mut g = layout(positions);
            assert!(!g.is_member(handle(PROGRAM), handle(SINK), pulse_channels));
            g.port_count(
                PROGRAM,
                Some(handle(PROGRAM).serial),
                Some(positions.len() as u32),
            );
            assert!(g.is_member(handle(PROGRAM), handle(SINK), pulse_channels));
        }
    }

    #[test]
    fn hidden_port_and_stale_bound_callbacks_cannot_certify_a_replacement() {
        let mut g = layout(&["FL", "FR"]);
        let old = handle(PROGRAM);
        g.port_count(PROGRAM, Some(old.serial + 1), Some(2));
        assert!(!g.is_member(old, handle(SINK), 1));
        g.port_count(PROGRAM, Some(old.serial), Some(2));
        assert!(g.is_member(old, handle(SINK), 1));
        g.remove(PROGRAM + 2);
        assert!(!g.is_member(old, handle(SINK), 1));
        g.port_count(PROGRAM, Some(old.serial), None);
        g.node(PROGRAM, Some(old.serial + 1), Some("Stream/Output/Audio"));
        ports(&mut g, PROGRAM, "out");
        wire(&mut g, 101, PROGRAM, SINK, 1);
        wire(&mut g, 102, PROGRAM, SINK, 2);
        let new = NativeObject {
            id: PROGRAM,
            serial: old.serial + 1,
        };
        g.port_count(PROGRAM, Some(old.serial), Some(2));
        assert!(!g.is_member(new, handle(SINK), 2));
        g.port_count(PROGRAM, Some(new.serial), Some(2));
        assert!(g.is_member(new, handle(SINK), 2));
        g.port_count(PROGRAM, Some(old.serial), None);
        assert!(g.is_member(new, handle(SINK), 2));
        g.take_changes(handle(SINK));
        g.port_count(PROGRAM, Some(new.serial), None);
        g.port_count(PROGRAM, Some(new.serial), Some(2));
        assert_eq!(g.take_changes(handle(SINK)), BTreeSet::from([PROGRAM]));
    }

    #[test]
    fn duplicated_swapped_and_unpositioned_channels_are_withheld() {
        let mut g = stereo();
        let miswire = |g: &mut Graph, link, from_ch, to_ch| {
            g.link(
                link,
                Some(handle(link).serial),
                Some(PROGRAM),
                Some(PROGRAM + from_ch),
                Some(SINK),
                Some(SINK + to_ch),
            )
        };
        miswire(&mut g, 102, 2u32, 1u32);
        assert!(!selected(&g, PROGRAM));
        miswire(&mut g, 101, 1u32, 2u32);
        assert!(!selected(&g, PROGRAM));
        wire(&mut g, 101, PROGRAM, SINK, 1);
        wire(&mut g, 102, PROGRAM, SINK, 2);
        assert!(selected(&g, PROGRAM));
        miswire(&mut g, 150, 1u32, 2u32);
        assert!(!selected(&g, PROGRAM));
        g.remove(150);
        assert!(selected(&g, PROGRAM));
        for positions in [
            &["FL", "FL"][..],
            &["UNK", "FR"][..],
            &["mystery", "FR"][..],
        ] {
            let mut unknown = layout(positions);
            unknown.port_count(PROGRAM, Some(handle(PROGRAM).serial), Some(2));
            assert!(!selected(&unknown, PROGRAM));
        }
    }

    #[test]
    fn removal_of_unseen_endpoint_retires_dangling_links() {
        let mut g = Graph::default();
        wire(&mut g, 101, PROGRAM, SINK, 1);
        wire(&mut g, 102, PROGRAM, SINK, 2);
        g.remove(PROGRAM);
        ports(&mut g, PROGRAM, "out");
        ports(&mut g, SINK, "in");
        node(&mut g, PROGRAM, "Stream/Output/Audio");
        node(&mut g, SINK, "Audio/Sink");
        assert!(!selected(&g, PROGRAM));
    }

    #[test]
    fn ambiguous_extra_render_link_revokes_only_its_possible_programs() {
        let mut g = stereo();
        g.link(
            170,
            Some(270),
            Some(PROGRAM),
            None,
            Some(SINK),
            Some(SINK + 1),
        );
        assert!(!selected(&g, PROGRAM));
        assert!(selected(&g, OTHER));
        g.remove(170);
        assert!(selected(&g, PROGRAM));
        // The source ID and the owner of its output port disagree.
        g.link(
            170,
            Some(270),
            Some(OTHER),
            Some(PROGRAM + 1),
            Some(SINK),
            Some(SINK + 1),
        );
        assert!(!selected(&g, PROGRAM));
        assert!(!selected(&g, OTHER));
        g.remove(170);
        assert!(selected(&g, PROGRAM));
        assert!(selected(&g, OTHER));
    }

    #[test]
    fn reported_recorder_must_be_a_distinct_fully_mapped_sink_of_the_exact_program() {
        let mut g = stereo();
        let check = |g: &Graph, program, selected, reported| {
            g.member_at_reported_sink(program, selected, 2, reported)
        };
        let program = handle(PROGRAM);
        let selected = handle(SINK);
        let first = handle(AWAY).serial as u32;
        assert!(!check(&g, program, selected, first));
        wire(&mut g, 161, PROGRAM, AWAY, 1);
        assert!(!check(&g, program, selected, first)); // only a single alternate channel
        wire(&mut g, 162, PROGRAM, AWAY, 2);
        assert!(check(&g, program, selected, first));
        assert!(!check(&g, handle(OTHER), selected, first));
        assert!(!check(
            &g,
            NativeObject {
                serial: program.serial + 1,
                ..program
            },
            selected,
            first
        ));
        assert!(!check(
            &g,
            program,
            NativeObject {
                serial: selected.serial + 1,
                ..selected
            },
            first
        ));
        for unrelated in [AWAY, selected.serial as u32, u32::MAX, 0] {
            assert!(!check(&g, program, selected, unrelated));
        }
        g.remove(101);
        assert!(!check(&g, program, selected, first));
    }
}
