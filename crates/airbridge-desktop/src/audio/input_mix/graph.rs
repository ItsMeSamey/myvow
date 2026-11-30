#[cfg(not(vow_pipewire_graph))]
use super::graph_state::NativeObject;
#[cfg(not(vow_pipewire_graph))]
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum GraphMode {
    #[default]
    Fallback,
    Pending,
    Active,
    Unavailable,
}

#[cfg(vow_pipewire_graph)]
mod native {
    use super::super::graph_state::{Graph, NativeObject};
    use super::GraphMode;
    use std::cell::UnsafeCell;
    use std::collections::BTreeSet;
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::ptr::NonNull;
    use std::time::{Duration, Instant};

    const SYNC_TIMEOUT: Duration = Duration::from_millis(100);
    const RECONNECT: Duration = Duration::from_millis(350);

    type Event = unsafe extern "C" fn(
        *mut c_void,
        u32,
        u32,
        u64,
        u32,
        u32,
        u32,
        u32,
        *const c_char,
        *const c_char,
        u32,
    );

    unsafe extern "C" {
        fn vow_pw_graph_open(cookie: u32, event: Event, data: *mut c_void) -> *mut c_void;
        fn vow_pw_graph_dispatch(watch: *mut c_void) -> c_int;
        fn vow_pw_graph_checkpoint(watch: *mut c_void) -> c_int;
        fn vow_pw_graph_close(watch: *mut c_void);
    }

    // The adapter invokes callbacks synchronously on this watch's owner thread.
    // The graph stays at a stable address through open, dispatch and close.
    struct Registry {
        graph: Graph,
        poisoned: bool,
    }

    unsafe extern "C" fn observe(
        data: *mut c_void,
        kind: u32,
        id: u32,
        serial: u64,
        node: u32,
        port: u32,
        peer: u32,
        peer_port: u32,
        class: *const c_char,
        channel: *const c_char,
        control: u32,
    ) {
        let state = unsafe { &mut *data.cast::<Registry>() };
        if state.poisoned {
            return;
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            // Both strings, when present, are NUL-terminated PipeWire properties
            // valid for this callback. The graph copies the properties it needs.
            let text = |p: *const c_char| {
                (!p.is_null())
                    .then(|| unsafe { CStr::from_ptr(p) }.to_str().ok())
                    .flatten()
            };
            let object_id = |value| (value != u32::MAX).then_some(value);
            let serial = (serial != u64::MAX && serial > 0).then_some(serial);
            let g = &mut state.graph;
            match kind {
                0 => g.node(id, serial, text(class)),
                1 => g.port(
                    id,
                    serial,
                    object_id(node),
                    text(class),
                    text(channel),
                    match control {
                        0 => Some(false),
                        1 => Some(true),
                        _ => None,
                    },
                ),
                2 => g.link(
                    id,
                    serial,
                    object_id(node),
                    object_id(port),
                    object_id(peer),
                    object_id(peer_port),
                ),
                3 => g.remove(id),
                4 => g.port_count(id, serial, object_id(node)),
                _ => state.poisoned = true,
            }
        }));
        state.poisoned |= result.is_err();
    }

    struct Connection {
        handle: NonNull<c_void>,
        state: Box<UnsafeCell<Registry>>,
        deadline: Option<Instant>,
    }

    impl Connection {
        fn open(cookie: u32) -> Option<Self> {
            let state = Box::new(UnsafeCell::new(Registry {
                graph: Graph::default(),
                poisoned: false,
            }));
            let data = state.get().cast();
            let handle = NonNull::new(unsafe { vow_pw_graph_open(cookie, observe, data) })?;
            Some(Self {
                handle,
                state,
                deadline: None,
            })
        }

        fn state(&self) -> &Registry {
            // Registry callbacks run only inside native calls on this thread.
            unsafe { &*self.state.get() }
        }

        fn take_changes(&mut self, sink: NativeObject) -> BTreeSet<u32> {
            unsafe { &mut *self.state.get() }.graph.take_changes(sink)
        }

        fn poll(&mut self) -> GraphMode {
            // A sleeping worker can wake with the checkpoint and intervening
            // link changes already queued. Dispatch them before judging liveness.
            let status = unsafe { vow_pw_graph_dispatch(self.handle.as_ptr()) };
            if self.state().poisoned {
                return GraphMode::Unavailable;
            }
            after_dispatch(status, &mut self.deadline, Instant::now())
        }
    }

    fn after_dispatch(status: c_int, deadline: &mut Option<Instant>, now: Instant) -> GraphMode {
        match status {
            1 => {
                *deadline = None;
                GraphMode::Active
            }
            0 if now < *deadline.get_or_insert(now + SYNC_TIMEOUT) => GraphMode::Pending,
            _ => GraphMode::Unavailable,
        }
    }

    impl Drop for Connection {
        fn drop(&mut self) {
            // Closing unregisters callbacks before their Rust state is dropped.
            unsafe { vow_pw_graph_close(self.handle.as_ptr()) };
        }
    }

    #[derive(Default)]
    pub(in super::super) struct GraphWatch {
        cookie: Option<u32>,
        connection: Option<Connection>,
        retry: Option<Instant>,
        verified: bool,
        mode: GraphMode,
        selected: Option<NativeObject>,
        retired_changes: BTreeSet<u32>,
        #[cfg(test)]
        fixture: Option<Graph>,
    }

    impl GraphWatch {
        #[cfg(test)]
        pub(in super::super) fn from_graph(graph: Graph) -> Self {
            Self { fixture: Some(graph), ..Self::default() }
        }

        fn retire(&mut self) {
            if let (Some(mut connection), Some(sink)) =
                (self.connection.take(), self.selected.take())
            {
                self.retired_changes.extend(connection.take_changes(sink));
            }
            if self.verified {
                self.mode = GraphMode::Unavailable;
                self.retry = Some(Instant::now() + RECONNECT);
            } else {
                self.mode = GraphMode::Fallback;
                self.retry = None;
            }
        }

        pub(in super::super) fn poll(&mut self, cookie: Option<u32>) -> GraphMode {
            let cookie = cookie.filter(|id| *id != 0);
            let now = Instant::now();
            if cookie.is_none() && self.verified {
                // A missing identity cannot establish which core owns the route.
                // Keep the established policy until a provider identifies itself.
                if self.connection.is_some() {
                    self.retire();
                }
                self.retry = Some(now);
                return GraphMode::Unavailable;
            }
            if self.cookie != cookie {
                let replaced = self.verified;
                self.retire();
                self.cookie = cookie;
                self.verified = false;
                self.mode = GraphMode::Fallback;
                self.retry = cookie.map(|_| now);
                // Notify the mixer even if the replacement core can complete
                // its first sync immediately. A new core owns a new set of IDs.
                if replaced {
                    return GraphMode::Unavailable;
                }
            }
            if self.retry.is_some_and(|when| now >= when) {
                self.retry = None;
                self.connection = cookie.and_then(Connection::open);
                if self.connection.is_none() {
                    self.retire();
                }
            }
            if let Some(connection) = self.connection.as_mut() {
                self.mode = connection.poll();
                match self.mode {
                    GraphMode::Active => self.verified = true,
                    GraphMode::Unavailable => self.retire(),
                    _ => {}
                }
            }
            self.mode
        }

        pub(in super::super) fn checkpoint(&mut self) -> bool {
            if self.mode == GraphMode::Active {
                if let Some(c) = &mut self.connection {
                    if unsafe { vow_pw_graph_checkpoint(c.handle.as_ptr()) } == 0 {
                        // Start the service timeout on the first unresolved dispatch.
                        // Queuing a request alone does not mean the worker has
                        // had an opportunity to receive the reply.
                        c.deadline = None;
                        self.mode = GraphMode::Pending;
                        return true;
                    }
                }
                self.retire();
            }
            false
        }

        pub(in super::super) fn member(
            &self,
            program: NativeObject,
            sink: NativeObject,
            channels: u8,
        ) -> bool {
            #[cfg(test)]
            if let Some(graph) = &self.fixture {
                return graph.is_member(program, sink, channels);
            }
            self.mode == GraphMode::Active
                && self
                    .connection
                    .as_ref()
                    .is_some_and(|c| c.state().graph.is_member(program, sink, channels))
        }

        pub(in super::super) fn has_render_link(
            &self,
            program: NativeObject,
            sink: NativeObject,
        ) -> bool {
            self.mode == GraphMode::Active
                && self
                    .connection
                    .as_ref()
                    .is_some_and(|c| c.state().graph.has_render_link(program, sink))
        }

        pub(in super::super) fn member_at_reported_sink(
            &self,
            program: NativeObject,
            selected: NativeObject,
            channels: u8,
            returned_index: u32,
        ) -> bool {
            self.mode == GraphMode::Active
                && self.connection.as_ref().is_some_and(|c| {
                    c.state().graph.member_at_reported_sink(
                        program,
                        selected,
                        channels,
                        returned_index,
                    )
                })
        }

        pub(in super::super) fn take_departures(&mut self, sink: NativeObject) -> BTreeSet<NativeObject> {
            #[cfg(test)]
            if let Some(graph) = &mut self.fixture {
                return graph.take_departures(sink);
            }
            if self.mode == GraphMode::Active {
                if let Some(c) = &mut self.connection {
                    return unsafe { &mut *c.state.get() }.graph.take_departures(sink);
                }
            }
            BTreeSet::new()
        }

        pub(in super::super) fn take_changes(&mut self, sink: NativeObject) -> BTreeSet<u32> {
            #[cfg(test)]
            if let Some(graph) = &mut self.fixture {
                return graph.take_changes(sink);
            }
            let mut changes = std::mem::take(&mut self.retired_changes);
            if self.mode == GraphMode::Active {
                self.selected = Some(sink);
                if let Some(c) = &mut self.connection {
                    changes.extend(c.take_changes(sink));
                }
            }
            changes
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn completed_checkpoint_survives_a_delayed_worker() {
            let start = Instant::now();
            let mut deadline = Some(start + SYNC_TIMEOUT);
            let resumed = start + SYNC_TIMEOUT + Duration::from_millis(25);
            assert_eq!(after_dispatch(1, &mut deadline, resumed), GraphMode::Active);
            assert!(deadline.is_none());
        }

        #[test]
        fn pending_checkpoint_expires_until_events_are_drained() {
            let start = Instant::now();
            let mut deadline = None;
            assert_eq!(after_dispatch(0, &mut deadline, start), GraphMode::Pending);
            assert_eq!(
                after_dispatch(0, &mut deadline, start + SYNC_TIMEOUT),
                GraphMode::Unavailable
            );
            assert_eq!(
                after_dispatch(-1, &mut deadline, start),
                GraphMode::Unavailable
            );
        }
    }
}

#[cfg(vow_pipewire_graph)]
pub(super) use native::GraphWatch;

#[cfg(not(vow_pipewire_graph))]
#[derive(Default)]
pub(super) struct GraphWatch {
    #[cfg(test)]
    fixture: Option<super::graph_state::Graph>,
}

#[cfg(not(vow_pipewire_graph))]
impl GraphWatch {
    #[cfg(test)]
    pub(super) fn from_graph(graph: super::graph_state::Graph) -> Self {
        Self { fixture: Some(graph) }
    }
    pub(super) fn poll(&mut self, _cookie: Option<u32>) -> GraphMode {
        GraphMode::Fallback
    }
    pub(super) fn checkpoint(&mut self) -> bool {
        false
    }
    pub(super) fn member(
        &self,
        _program: NativeObject,
        _sink: NativeObject,
        _channels: u8,
    ) -> bool {
        #[cfg(test)]
        if let Some(graph) = &self.fixture {
            return graph.is_member(_program, _sink, _channels);
        }
        false
    }
    pub(super) fn has_render_link(&self, _program: NativeObject, _sink: NativeObject) -> bool {
        false
    }
    pub(super) fn member_at_reported_sink(
        &self,
        _program: NativeObject,
        _selected: NativeObject,
        _channels: u8,
        _returned_index: u32,
    ) -> bool {
        false
    }
    pub(super) fn take_departures(&mut self, _sink: NativeObject) -> BTreeSet<NativeObject> {
        #[cfg(test)]
        if let Some(graph) = &mut self.fixture {
            return graph.take_departures(_sink);
        }
        BTreeSet::new()
    }
    pub(super) fn take_changes(&mut self, _sink: NativeObject) -> BTreeSet<u32> {
        #[cfg(test)]
        if let Some(graph) = &mut self.fixture {
            return graph.take_changes(_sink);
        }
        BTreeSet::new()
    }
}
