use super::*;

pub(super) fn eligible(info: &SinkInputInfo<'_>, own_client: u32) -> bool {
    !info.corked && capturable(info, own_client)
}

pub(super) fn capturable(info: &SinkInputInfo<'_>, own_client: u32) -> bool {
    info.client.is_some_and(|client| client != own_client)
        && info.proplist.get_str("vow.managed").as_deref() != Some("voiceover-wifi")
        && !info.mute
        && (!info.has_volume || !info.volume.is_muted())
}

// Direct recordings follow programs across PipeWire sink moves without a
// Pulse subscription event. Check the destination after copying each batch.
pub(super) struct Membership {
    request: Operation<dyn FnMut(ListResult<&SinkInputInfo>)>,
    inputs: Rc<RefCell<Option<BTreeSet<u32>>>>,
    pub(super) expires: Instant,
}
impl Membership {
    pub(super) fn start(pulse: &Pulse, sink: u32, now: Instant) -> Self {
        let inputs = Rc::new(RefCell::new(Some(BTreeSet::new())));
        let observed = Rc::clone(&inputs);
        let own = pulse.context.get_index();
        let request = pulse
            .context
            .introspect()
            .get_sink_input_info_list(move |entry| {
                let mut result = observed.borrow_mut();
                match entry {
                    ListResult::Item(info)
                        if info.sink == sink && own.is_some_and(|own| eligible(info, own)) =>
                    {
                        if let Some(entries) = result.as_mut() {
                            entries.insert(info.index);
                        }
                    }
                    ListResult::Error => *result = None,
                    _ => {}
                }
            });
        Self {
            request,
            inputs,
            expires: now + CAPTURE_STORAGE_TIME,
        }
    }
    pub(super) fn running(&self) -> bool {
        self.request.get_state() == OperationState::Running
    }
    pub(super) fn confirmed(&self, now: Instant) -> Option<BTreeSet<u32>> {
        if now >= self.expires || self.request.get_state() != OperationState::Done {
            return None;
        }
        self.inputs.borrow_mut().take()
    }
}
impl Drop for Membership {
    fn drop(&mut self) {
        if self.running() {
            self.request.cancel();
        }
    }
}
