//! Frozen exact prior owned-decoder path for deterministic parity.
use super::*;

impl Mixer {
    fn receive_frozen_owned(&self, epoch: [u8; 16], kind: Kind, data: &[u8], now: Instant) {
        let Ok(mut state) = self.0.try_lock() else {
            return;
        };
        if state.epoch != Some(epoch) || !state.capable {
            return;
        }
        match kind {
            Kind::StreamVolume if data.len() == 17 && data[16] <= 150 => {
                let id = u32::from_le_bytes(data[..4].try_into().unwrap());
                let token = u32::from_le_bytes(data[4..8].try_into().unwrap());
                let seq = u64::from_le_bytes(data[8..16].try_into().unwrap());
                if state.applied.get(&id).copied().unwrap_or(0) < seq
                    && state
                        .local
                        .iter()
                        .any(|e| e.stream.id == id && e.token == token && e.stream.volume.is_some())
                {
                    state.applied.insert(id, seq);
                    state.incoming.insert(id, u16::from(data[16]));
                }
            }
            Kind::StreamPage if data.len() >= HEADER => {
                let revision = u64::from_le_bytes(data[..8].try_into().unwrap());
                let index = usize::from(data[8]);
                let count = usize::from(data[9]);
                if revision == 0
                    || revision < state.remote_revision
                    || count > LIMIT / PAGE
                    || index >= count
                {
                    return;
                }
                let Some(entries) = decode(&data[HEADER..]) else {
                    return;
                };
                if index + 1 < count && entries.len() != PAGE || count > 1 && entries.is_empty() {
                    return;
                }
                if revision != state.remote_revision {
                    state.pages = vec![None; count];
                    state.remote_revision = revision;
                    state.pages_published = false;
                }
                if state.pages.len() != count {
                    return;
                }
                // Periodic refreshes use the same revision and byte-level
                // entry identity. Once this exact page set has been published,
                // renewal needs no full-list clone or pending-token rescan.
                // A partial or invalid complete set is not a publication.
                if state.pages[index].as_ref() == Some(&entries) {
                    if state.pages_published {
                        state.received = Some(now);
                    }
                    return;
                }
                state.pages_published = false;
                state.pages[index] = Some(entries);
                if state.pages.iter().any(Option::is_none) {
                    return;
                }
                let mut list = Vec::new();
                for entry in state.pages.iter().flatten().flatten() {
                    if list.iter().any(|e: &Entry| e.stream.id == entry.stream.id) {
                        return;
                    }
                    list.push(entry.clone());
                    #[cfg(test)]
                    tests::count_remote_clone();
                }
                state.pending.retain(|id, r| {
                    list.iter()
                        .any(|e| e.stream.id == *id && e.token == r.token)
                });
                state.remote = list;
                state.received = Some(now);
                state.pages_published = true;
            }
            _ => {}
        }
    }
}

impl State {
    fn packet_frozen_encoding(&mut self, now: Instant) -> Option<(Kind, Vec<u8>)> {
        if !self.capable {
            return None;
        }
        if let Some((&id, req)) = self.pending.iter_mut().find(|(_, r)| now >= r.due) {
            let mut buf = Vec::with_capacity(17);
            buf.extend(id.to_le_bytes());
            buf.extend(req.token.to_le_bytes());
            buf.extend(req.seq.to_le_bytes());
            buf.push(req.percent as u8);
            req.due = now + RETRY;
            req.remaining -= 1;
            if req.remaining == 0 {
                self.pending.remove(&id);
            }
            return Some((Kind::StreamVolume, buf));
        }
        if !self.due.is_some_and(|at| now >= at) {
            return None;
        }
        let pages = self.local.len().div_ceil(PAGE).max(1);
        let mut buf = Vec::with_capacity(960);
        buf.extend(self.revision.to_le_bytes());
        buf.push(self.page as u8);
        buf.push(pages as u8);
        for entry in self.local.iter().skip(self.page * PAGE).take(PAGE) {
            let s = &entry.stream;
            buf.extend(s.id.to_le_bytes());
            buf.extend(entry.token.to_le_bytes());
            buf.extend([
                s.volume.map_or(255, |v| v as u8),
                s.muted as u8,
                s.app.len() as u8,
                s.title.len() as u8,
            ]);
            buf.extend(s.app.as_bytes());
            buf.extend(s.title.as_bytes());
        }
        self.page = (self.page + 1) % pages;
        self.due = Some(
            now + if self.page == 0 {
                REFRESH
            } else {
                Duration::from_millis(5)
            },
        );
        Some((Kind::StreamPage, buf))
    }
}

fn test_pages(count: usize, now: Instant) -> Vec<Vec<u8>> {
    let mut sender = State::default();
    sender.capable = true;
    let rows: Vec<_> = (0..count).map(|id| Stream {
        id: id as u32,
        app: format!("a{id}é🦀"),
        title: if id % 3 == 0 { String::new() } else { format!("Window {id} 🎧") },
        volume: (id % 5 != 0).then_some((id % 151) as u16),
        muted: id % 2 == 0,
    }).collect();
    let mut prior=State::default();prior.capable=true;
    assert_eq!(prior.replace_local(rows.clone()),count!=0);
    assert_eq!(sender.replace_local(rows),count!=0);
    if count==0 {sender.revision=1;prior.revision=1;}
    sender.due=Some(now);prior.due=Some(now);
    (0..count.div_ceil(PAGE).max(1)).map(|i| {
        let at=now + Duration::from_millis(5*i as u64);
        let (kind, body) = sender.packet(at).unwrap();
        let (old_kind,old_body)=prior.packet_frozen_encoding(at).unwrap();
        assert!(matches!(kind,Kind::StreamPage) && matches!(old_kind,Kind::StreamPage));
        assert_eq!(body,old_body);
        body
    }).collect()
}

fn same(a: &Mixer,b: &Mixer) {
    let a=a.0.lock().unwrap();let b=b.0.lock().unwrap();
    assert_eq!(a.epoch,b.epoch);
    assert_eq!(a.capable,b.capable);
    assert_eq!(a.remote,b.remote);
    assert_eq!(a.remote_revision,b.remote_revision);
    assert_eq!(a.received,b.received);
    assert_eq!(a.pages,b.pages);
    assert_eq!(a.pages_published,b.pages_published);
    let pending=|s: &State| s.pending.iter().map(|(id,r)|(*id,r.token,r.percent,r.seq,r.remaining,r.due)).collect::<Vec<_>>();
    assert_eq!(pending(&a),pending(&b));
    assert_eq!(a.applied,b.applied);
    assert_eq!(a.incoming,b.incoming);
}

#[test]
fn byte_comparison_matches_strict_decoder_for_mutations_and_boundaries() {
    let now=Instant::now();
    let mut mutations=0usize;
    for count in [0,1,8,9,32,128] {
        for data in test_pages(count,now) {
            let body=&data[HEADER..];
            let owned=decode(body).unwrap();
            assert!(page_matches_entries(body,&owned));
            let mut variants=body.to_vec();
            for i in 0..body.len() {
                for bit in 0..8 {
                    variants[i]^=1<<bit;
                    assert_eq!(page_matches_entries(&variants,&owned),decode(&variants).as_ref()==Some(&owned));
                    variants[i]^=1<<bit;
                    mutations+=1;
                }
                assert_eq!(page_matches_entries(&body[..i],&owned),decode(&body[..i]).as_ref()==Some(&owned));
            }
            variants.push(0);
            assert!(!page_matches_entries(&variants,&owned));
            assert_ne!(decode(&variants).as_ref(),Some(&owned));
        }
    }
    assert!(mutations>30_000, "{mutations}");
}

#[test]
fn retained_receive_exact_freshness_identity_and_allocation_parity() {
    let epoch=[17;16];let other=[18;16];let now=Instant::now();
    for count in [0,1,8,9,32,128] {
        let pages=test_pages(count,now);
        let old=Mixer::default();let new=Mixer::default();
        for m in [&old,&new] {m.bind(Some(epoch));assert!(m.advertise(epoch,now));}
        let apply=|epoch,body:&[u8],at| {
            old.receive_frozen_owned(epoch,Kind::StreamPage,body,at);
            new.receive(epoch,Kind::StreamPage,body,at);
            same(&old,&new);
        };
        for page in pages.iter().rev() { apply(epoch,page,now); }
        for page in &pages { apply(epoch,page,now+REFRESH); }
        let renewed=now+REFRESH;
        let (ok, allocations)=super::tests::count_allocations(|| {
            for page in &pages {new.receive(epoch,Kind::StreamPage,page,renewed);}
            true
        });
        assert!(ok);assert_eq!(allocations,0);same(&old,&new);
        for m in [&old,&new] {
            let mut state=m.0.lock().unwrap();
            if let Some(entry)=state.remote.iter().find(|e|e.stream.volume.is_some()) {
                let id=entry.stream.id;let token=entry.token;
                state.pending.insert(id,Request{token,percent:50,seq:7,remaining:2,due:renewed});
            }
        }
        same(&old,&new);
        let mut malformed=pages[0].clone();malformed.push(0);
        apply(epoch,&malformed,renewed+REFRESH);
        if count>0 {
            let mut changed=pages[0].clone();
            changed[HEADER+8]=if changed[HEADER+8]==12 {13}else{12};
            apply(epoch,&changed,renewed+REFRESH);
            apply(epoch,&pages[0],renewed+REFRESH);
            let mut bad_label=pages[0].clone();bad_label[HEADER+12]=0xff;
            apply(epoch,&bad_label,renewed+REFRESH);
            apply(epoch,&pages[0][..pages[0].len()-1],renewed+REFRESH);
        }
        for page in &pages {apply(other,page,renewed+REFRESH);}
        let mut newer=pages.clone();
        for page in &mut newer {
            let rev=u64::from_le_bytes(page[..8].try_into().unwrap());
            page[..8].copy_from_slice(&(rev+1).to_le_bytes());
        }
        let later=renewed+REFRESH;
        apply(epoch,&newer[0],later);
        apply(epoch,&newer[0],later);
        for page in &pages {apply(epoch,page,later);}
        for page in &newer[1..] {apply(epoch,page,later);}
        for page in &newer {apply(epoch,page,later+REFRESH);}
        for m in [&old,&new] {m.bind(Some(other));assert!(m.advertise(other,later));}
        same(&old,&new);
        for page in &newer {apply(epoch,page,later);apply(other,page,later);}
    }
}
