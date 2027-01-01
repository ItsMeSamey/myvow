//! Synthetic exact frozen pre-change mixer regression oracle.
use super::*;
use std::hint::black_box;

impl Mixer {
    fn drain_frozen_per_frame(
        &mut self,
        now: u64,
        out: &mut [i16],
    ) -> (usize, Option<CaptureTiming>, Option<u64>) {
        let Some(mut frame) = self
            .inputs
            .values()
            .filter(|i| !i.suspended)
            .filter_map(Input::first)
            .min()
        else {
            return (0, None, None);
        };
        // Never wait for a tap which hasn't started or has gone idle. A late
        // live tap gets at most one capture packet to catch up with its peers.
        let tap_frontier = self
            .inputs
            .values()
            .filter(|i| {
                !i.suspended
                    && now.saturating_sub(i.last_delivery) < i.duration_ns.saturating_add(GRACE_NS)
            })
            .filter_map(|i| i.next)
            .filter(|end| *end >= frame)
            .min()
            .unwrap_or(u64::MAX);
        let wall = frame_at(now);
        let granule = (out.len() / CHANNELS).min(PACKET_FRAMES) as u64;
        let packet_end = frame.saturating_add(granule);
        // If a complete capture packet is already queued and only the wall
        // clock limits it, wait for that packet's end. A fast poller otherwise
        // pushes individual PCM frames into the encoder separately.
        if wall < packet_end
            && tap_frontier >= packet_end
            && self
                .inputs
                .values()
                .any(|i| !i.suspended && i.covers(frame, packet_end))
        {
            return (0, None, None);
        }
        let ready_until = tap_frontier.min(wall);
        let start = frame;
        let mut timing = BlockTiming::default();
        let mut positioned = true;
        let mut count = 0;
        for pair in out.chunks_exact_mut(CHANNELS) {
            if frame >= ready_until {
                break;
            }
            let mut contributed = false;
            let mut sum = [0i64; CHANNELS];
            let elapsed_ns = frame_duration((count / CHANNELS) as u64);
            for input in self
                .inputs
                .values_mut()
                .filter(|i| !i.suspended && i.first() == Some(frame))
            {
                contributed = true;
                let fragment = input.fragments.front_mut().unwrap();
                positioned &= fragment.positioned;
                timing.include(fragment, frame, elapsed_ns);
                fragment.cursor = frame + 1;
                if fragment.cursor == fragment.end {
                    input.fragments.pop_front();
                }
                for (dst, sample) in sum.iter_mut().zip(input.pcm.pop_front().unwrap()) {
                    *dst += i64::from(sample);
                }
            }
            if !contributed {
                break;
            }
            if let Some(gain) = self.output_gain {
                // Retain mix headroom until the selected output's gain is applied.
                for ((dst, sample), gain) in pair.iter_mut().zip(sum).zip(gain) {
                    *dst = (sample as f64 * gain).round() as i16;
                }
            } else {
                for (dst, sample) in pair.iter_mut().zip(sum) {
                    *dst = sample.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
                }
            }
            frame += 1;
            count += CHANNELS;
        }
        if count > 0 {
            self.handoff_discontinuity |= self.emitted.is_some_and(|end| start > end);
            self.emitted = Some(frame);
        }
        (count, timing.finish(), (count > 0 && positioned).then_some(start))
    }
}

fn at(n:u64)->u64{(n*1_000_000_000).div_ceil(u64::from(SAMPLE_RATE))}
fn stamp(n:u64,uncertainty_ns:u64)->Option<CaptureTiming>{Some(CaptureTiming{time_ns:at(n),uncertainty_ns})}
fn make(taps:usize,layout:u8,hasher:std::collections::hash_map::RandomState)->Mixer {
    let mut m=Mixer::default();m.inputs=HashMap::with_hasher(hasher);
    for id in 0..taps as u32 {m.add(id);if layout==1 && id%4==2{m.suspend(id);}}
    if layout==2 {m.set_gain([0.8,1.15]);}
    m
}
fn stage(m:&mut Mixer,taps:usize,layout:u8,frame:u64,frames:usize)->u64 {
    let now=at(frame+frames as u64+120);
    let pcm:[i16;PACKET_FRAMES*CHANNELS]=std::array::from_fn(|i| ((i*371+(frame as usize%97)*41)%40_000) as i32 as i16);
    for id in 0..taps as u32 {
        if layout==1 && (id%4==2 || id%4==3){continue;}
        if layout==2 && frames>=2 {
            let first=frames/2;
            m.begin_batch(id,frames,now);
            m.push(id,&pcm[..first*CHANNELS],stamp(frame,id as u64*137),now);
            m.push(id,&pcm[first*CHANNELS..frames*CHANNELS],if id%3==0{None}else{stamp(frame+first as u64,id as u64*137)},now);
        } else {
            m.push(id,&pcm[..frames*CHANNELS],stamp(frame,id as u64*51),now);
        }
    }
    now
}
fn drain(m:&mut Mixer,now:u64,out:&mut [i16],variant:usize)->(usize,Option<CaptureTiming>,Option<u64>){
    if variant==0 {m.drain_frozen_per_frame(black_box(now),black_box(out))}
    else {m.drain_positioned(black_box(now),black_box(out))}
}
fn same_state(a:&Mixer,b:&Mixer){
    assert_eq!((a.emitted,a.handoff_discontinuity,a.output_gain),(b.emitted,b.handoff_discontinuity,b.output_gain));
    assert_eq!(a.inputs.len(),b.inputs.len());
    for (id,x) in &a.inputs{
        let y=&b.inputs[id];
        assert_eq!((x.next,x.position_expires,x.observed,x.last_delivery,x.duration_ns,x.batch,x.suspended),(y.next,y.position_expires,y.observed,y.last_delivery,y.duration_ns,y.batch,y.suspended));
        assert_eq!(x.pcm,y.pcm);assert_eq!(x.fragments.len(),y.fragments.len());
        for (a,b) in x.fragments.iter().zip(&y.fragments) {
            assert_eq!((a.start,a.cursor,a.end,a.timing,a.positioned),(b.start,b.cursor,b.end,b.timing,b.positioned));
        }
    }
}
#[test]
fn fragment_runs_match_frozen_current_drains() {
    let mut cases=0;
    for taps in [1,2,4,8,16,32] {
        for layout in 0..3 {
            for frames in [48,96,120] {
                let h=std::collections::hash_map::RandomState::new();
                let mut a=make(taps,layout,h.clone());let mut b=make(taps,layout,h);
                for turn in 0..8_u64 {
                    let frame=10_000+turn*frames as u64;
                    let now=stage(&mut a,taps,layout,frame,frames);
                    assert_eq!(stage(&mut b,taps,layout,frame,frames),now);
                    let mut left=[17_i16;PACKET_FRAMES*CHANNELS];let mut right=left;
                    let x=drain(&mut a,now,&mut left,0);let y=drain(&mut b,now,&mut right,1);
                    assert_eq!(x,y);assert_eq!(left,right);same_state(&a,&b);
                    assert!(x.0>0 && x.0<=frames*CHANNELS);
                    cases+=1;
                }
            }
        }
    }
    // Real silent contributor then no queued next frame, unchanged output suffix.
    let h=std::collections::hash_map::RandomState::new();let mut a=make(1,0,h.clone());let mut b=make(1,0,h);
    a.push(0,&[0,0],stamp(10,0),at(11));b.push(0,&[0,0],stamp(10,0),at(11));
    let mut x=[11;4];let mut y=x;assert_eq!(drain(&mut a,at(500),&mut x,0),drain(&mut b,at(500),&mut y,1));assert_eq!(x,y);assert_eq!(x,[0,0,11,11]);same_state(&a,&b);
    assert_eq!(cases,432);
    println!("VOW_FRAGMENT_RUN_EXACT drain_cases={cases} silent_gap=1");
}
#[test]
fn fragment_run_boundaries_match_frozen_cursor_samples_and_timing() {
    // Exact valid queue state, including fragments with separate origins,
    // mid-fragment cursors, inactive/suspended taps, gaps and wraparound.
    let mut cases=0;
    for run in [1usize,2,3,31,63,64,65,127,128,129] {
        for len in [0usize,1,2,3,63,64,65,127,128,129,321,513] {
            for mode in 0..5 {
                let hash=std::collections::hash_map::RandomState::new();
                let mut a=make(4,0,hash.clone());
                let mut b=make(4,0,hash);
                for mixer in [&mut a,&mut b] {
                    if mode==1 {mixer.set_gain([1.9,0.3]);}
                    if mode==2 {mixer.set_gain([0.0,2.0]);}
                    if mode==3 {mixer.emitted=Some(90);}
                    for id in 0..4u32 {
                        let input=mixer.inputs.get_mut(&id).unwrap();
                        input.suspended=mode==2 && id==3;
                        // Force deque wrap with exact same remaining contents.
                        input.pcm.reserve(512);
                        let capacity=input.pcm.capacity();
                        input.pcm.extend(std::iter::repeat_n([1,2],capacity-8));
                        for _ in 0..capacity-9 {assert_eq!(input.pcm.pop_front(),Some([1,2]));}
                        // Preserve one element at the actual advanced head and
                        // replace it with the first synthetic PCM frame.
                        *input.pcm.front_mut().unwrap()=[32767,-32768];
                        let first=100+u64::from(id)*(run as u64/3);
                        for (piece, (from,n)) in [(first,run),(first+run as u64+if mode==3 {7}else{0},run+1)].into_iter().enumerate() {
                            let origin=from.saturating_sub(u64::from(id));
                            let end=from+n as u64;
                            let timing=if mode==4 && id==1 {None}else{Some(CaptureTiming{time_ns:if id==2 {u64::MAX-1000}else{at(origin)},uncertainty_ns:if id==3 {u64::MAX-7}else{u64::from(id)*71}})};
                            input.fragments.push_back(Fragment {start:origin,cursor:from,end,timing,positioned:mode!=4 || id!=1});
                            input.pcm.extend((usize::from(piece==0)..n).map(|j| {
                                if piece==1 && id==2 {[0,0]} else if j%2==0 {[32767,-32768]} else {[-1200,1234]}
                            }));
                            input.next=Some(end);
                        }
                        if run>=31 {assert!(!input.pcm.as_slices().1.is_empty());}
                        assert_eq!(input.pcm.len(),2*run+1);
                    }
                }
                let mut left=vec![1234i16;len];let mut right=left.clone();
                for turn in 0..3 {
                    let now=if mode==0 {at(100+run as u64+turn)} else {at(1_000)};
                    let x=drain(&mut a,now,&mut left,0);let y=drain(&mut b,now,&mut right,1);
                    assert_eq!(x,y,"run={run} len={len} mode={mode} turn={turn}");
                    assert_eq!(left,right);same_state(&a,&b);
                }
                cases+=1;
            }
        }
    }
    assert_eq!(cases,600);
}
