use super::*;
use graph_state::Graph;
use airbridge_core::{Config, Mode, PairingKey};

const PROGRAM: u32 = 10;
const SELECTED: u32 = 40;
const AWAY: u32 = 50;

fn native(id: u32) -> NativeObject {
    NativeObject { id, serial: 100 + u64::from(id) }
}
fn node(graph: &mut Graph, id: u32, class: &str, direction: &str) {
    graph.node(id, Some(native(id).serial), Some(class));
    for (channel, position) in [(1, "FL"), (2, "FR")] {
        graph.port(id + channel, Some(native(id + channel).serial), Some(id),
            Some(direction), Some(position), Some(false));
    }
    if class == "Stream/Output/Audio" {
        graph.port_count(id, Some(native(id).serial), Some(2));
    }
}
fn wire(graph: &mut Graph, first: u32, program: u32, sink: u32) {
    for channel in 1..=2 {
        graph.link(first + channel, Some(native(first + channel).serial), Some(program),
            Some(program + channel), Some(sink), Some(sink + channel));
    }
}
fn unselected(graph: &mut Graph) {
    graph.remove(101);
    graph.remove(102);
}
fn graph() -> Graph {
    let mut graph = Graph::default();
    node(&mut graph, PROGRAM, "Stream/Output/Audio", "out");
    node(&mut graph, SELECTED, "Audio/Sink", "in");
    node(&mut graph, AWAY, "Audio/Sink", "in");
    wire(&mut graph, 100, PROGRAM, SELECTED);
    graph.take_changes(native(SELECTED));
    graph.take_departures(native(SELECTED));
    graph
}

// The real ProgramMix path must revoke the admitted cohort even after the
// fresh global inventory has filtered its corked member out of program_nodes.
fn ending_after_graph_change(change: impl FnOnce(&mut Graph), removed: bool) -> bool {
    let key = PairingKey::generate().unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let sender = Session::start(Config { bind, mode: Mode::Host, key: key.clone() }).unwrap();
    let _peer = Session::start(Config { bind, mode: Mode::Join(sender.local_addr()), key }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !sender.has_authenticated_peer() {
        assert!(Instant::now() < deadline, "local fixture did not authenticate");
        thread::sleep(Duration::from_millis(1));
    }
    let now = Instant::now();
    let monitor = Monitor { source: 5, sink: SELECTED };
    let member = Program { input: 11, sink: SELECTED, channels: 2,
        native: Some(native(PROGRAM)), eligible: true };
    let (written, receipt) = sender.push_capture_interval(&[9, 0], None);
    assert_eq!(written, 2);
    let mut mix = ProgramMix::default();
    mix.graph_sink = Some(native(SELECTED));
    mix.interval.admitted(receipt.unwrap(), now, &BTreeSet::from([member.input]),
        &BTreeMap::from([(member.input, member)]));
    let mut observations = BTreeMap::new();
    if !removed {
        observations.insert(member.input, ObservedProgram {
            client: Some(1), uncorked: false,
            program: Program { eligible: false, ..member }, corked: true,
        });
    }
    assert!(!mix.interval.observe(&observations, monitor, now));
    assert!(mix.program_nodes.is_empty());
    let mut graph = graph();
    change(&mut graph);
    mix.graph = GraphWatch::from_graph(graph);
    mix.apply_graph(native(SELECTED), now);
    mix.interval.finish().is_some()
}

#[test]
fn native_route_move_then_cork_revokes_tail_even_with_unchanged_pulse_sink() {
    assert!(!ending_after_graph_change(|graph| {
        unselected(graph);
        wire(graph, 200, PROGRAM, AWAY);
    }, false));
}

#[test]
fn native_route_move_then_removal_revokes_tail_after_filtered_inventory() {
    assert!(!ending_after_graph_change(|graph| {
        unselected(graph);
        wire(graph, 200, PROGRAM, AWAY);
        graph.remove(PROGRAM);
    }, true));
}

#[test]
fn native_route_away_and_back_before_dispatch_revokes_old_tail() {
    assert!(!ending_after_graph_change(|graph| {
        unselected(graph);
        wire(graph, 200, PROGRAM, AWAY);
        graph.remove(201);
        graph.remove(202);
        wire(graph, 100, PROGRAM, SELECTED);
    }, false));
}

#[test]
fn ordinary_cork_unlink_without_alternate_route_preserves_tail() {
    assert!(ending_after_graph_change(unselected, false));
    assert!(ending_after_graph_change(|graph| graph.remove(PROGRAM), true));
}

#[test]
fn partial_fanout_relink_and_format_refresh_preserve_same_route_tail() {
    assert!(ending_after_graph_change(|graph| {
        wire(graph, 200, PROGRAM, AWAY);
        graph.remove(101); // one selected render link remains throughout
        wire(graph, 100, PROGRAM, SELECTED);
        graph.port_count(PROGRAM, Some(native(PROGRAM).serial), None);
        graph.port_count(PROGRAM, Some(native(PROGRAM).serial), Some(2));
    }, false));
}

#[test]
fn same_route_full_relink_without_other_render_output_preserves_tail() {
    assert!(ending_after_graph_change(|graph| {
        unselected(graph);
        wire(graph, 100, PROGRAM, SELECTED);
    }, false));
}

#[test]
fn recorder_links_and_other_program_departures_preserve_tail() {
    assert!(ending_after_graph_change(|graph| {
        node(graph, 60, "Stream/Input/Audio", "in");
        wire(graph, 300, PROGRAM, 60);
        graph.remove(301);
        node(graph, 20, "Stream/Output/Audio", "out");
        wire(graph, 400, 20, AWAY);
    }, false));
}

#[test]
fn reused_native_id_does_not_assign_new_program_departure_to_old_tail() {
    assert!(ending_after_graph_change(|graph| {
        graph.remove(PROGRAM);
        graph.node(PROGRAM, Some(native(PROGRAM).serial + 1), Some("Stream/Output/Audio"));
        for (channel, position) in [(1, "FL"), (2, "FR")] {
            graph.port(PROGRAM + channel, Some(900 + u64::from(channel)), Some(PROGRAM),
                Some("out"), Some(position), Some(false));
        }
        graph.port_count(PROGRAM, Some(native(PROGRAM).serial + 1), Some(2));
        wire(graph, 200, PROGRAM, AWAY);
    }, true));
}

#[test]
fn settled_partial_selected_route_with_complete_alternate_revokes_tail() {
    assert!(!ending_after_graph_change(|graph| {
        wire(graph, 200, PROGRAM, AWAY);
        graph.remove(101);
        assert!(graph.has_render_link(native(PROGRAM), native(SELECTED)));
        assert!(!graph.is_member(native(PROGRAM), native(SELECTED), 2));
        assert!(graph.is_member(native(PROGRAM), native(AWAY), 2));
    }, false));
}

#[test]
fn fully_mirrored_selected_and_alternate_outputs_preserve_tail() {
    assert!(ending_after_graph_change(|graph| {
        wire(graph, 200, PROGRAM, AWAY);
        assert!(graph.is_member(native(PROGRAM), native(SELECTED), 2));
        assert!(graph.is_member(native(PROGRAM), native(AWAY), 2));
    }, false));
}
