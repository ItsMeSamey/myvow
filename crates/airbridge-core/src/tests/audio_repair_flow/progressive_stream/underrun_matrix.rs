use super::*;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault { Clean, NetworkDelay(u64), NetworkMissing, NetworkReorder, WorkerDelay(u64), CallbackDelay(u64) }
const END_US: u64 = 900_000;
const FIRST_CALLBACK_US: u64 = 30_000;
const SPIKE_US: u64 = 400_000;
const TICK_US: u64 = 50;

#[derive(Debug, PartialEq, Eq)]
struct Counts {
    packets: usize, omitted: usize, late: usize, callbacks: u64, missed_callbacks: u64, wanted: u64,
    pcm: u64, starved: u64, priming: u64, underruns: u64, dropped: u64,
    original: u64, history: u64, concealed: u64, source_misses: u64,
    peak_queue: usize, final_recovery: usize, worker_late_us: u64, callback_late_us: u64,
    pcm_sha256: String,
}

fn cpu_ns() -> u64 {
    let mut stamp = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // Pure current test thread measurement, no priority or clock changes.
    assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut stamp) }, 0);
    stamp.tv_sec as u64 * 1_000_000_000 + stamp.tv_nsec as u64
}
fn percentiles(samples: &mut [u64]) -> (u64,u64) {
    assert!(!samples.is_empty()); samples.sort_unstable();
    (samples[(samples.len()-1)/2], samples[(samples.len()-1)*95/100])
}
fn at(start:Instant, us:u64)->Instant { start + Duration::from_micros(us) }
fn us(start:Instant, t:Instant)->u64 { t.saturating_duration_since(start).as_micros() as u64 }

#[derive(Debug)]
struct TraceSnapshot {
    fifo_read: usize, fifo_write: usize, route_frames: usize, writable_frames: usize,
    staging_advance: usize, callback_frames: usize, stable_callback: Option<(u64,usize)>,
    route: Option<u64>, source_deadline: Option<(u64,u64)>, next_wake: Option<u64>,
    margins: (usize,usize,usize), stream_hold: (usize,usize), recovery_frames: usize,
    phase_rate: (u32,u32), underruns: u64,
}
#[derive(Debug)]
enum TraceRow {
    Arrival { t:u64, arrival:u64, slot:usize, status:codec::Arrival },
    Worker { t:u64, before:TraceSnapshot, after:TraceSnapshot },
    Commit { t:u64, sequence:u64, received:u64, due:u64, committed:u64, route:u64, reserved:Option<usize> },
    Publication { t:u64, epoch:u64, cursor:Option<usize>, written:usize, expected:usize,
        concealed:bool, recovery:usize, buffered:bool, source:Option<codec::DecodedSource>, pcm_sha256:String },
    Callback { t:u64, requested:usize, furnished:usize, before:TraceSnapshot, after:TraceSnapshot },
}
fn trace_snapshot(shared:&Shared, decoder:&codec::Playback, start:Instant)->TraceSnapshot {
    let (_,c)=shared.playback_capacity();
    TraceSnapshot {
        fifo_read: shared.playback.read_cursor(), fifo_write: shared.playback.write_cursor(),
        route_frames:c.route_frames,writable_frames:c.writable_frames,staging_advance:c.staging_advance,
        callback_frames:c.callback_frames,stable_callback:c.stable_callback,route:c.playing_route,
        source_deadline:decoder.source_deadline_for_test().map(|(seq,at)|(seq,us(start,at))),
        next_wake:decoder.next_wake().map(|at|us(start,at)),
        margins:decoder.recovery_margin_for_test(), stream_hold:decoder.stream_hold_snapshot_for_test(),
        recovery_frames:shared.playout.recovery_frames(),phase_rate:shared.playout.playback_clock_for_test(),
        underruns:shared.underruns.load(Ordering::Relaxed),
    }
}
fn settle_observed(player:&mut codec::Playback, receiver:&Shared, start:Instant, at:Instant,
    budget:usize, rows:&mut Vec<TraceRow>) {
    // Same real native sink, queue admission, route and re-use as existing
    // settle(); only native DecodedSource and actual publication cursor captured.
    receiver.playback.set_demand_worker_test_time(Some(at));
    player.set_measured_hold_route(receiver.playout.recovery_epoch());
    player.drain_to_route_budget_observed(
        at,Some(receiver),budget,||receiver.playback_capacity(),
        |&epoch,frames,step|receiver.reuse_playback_reserve(epoch,frames,step),
        true,
        |epoch,pcm,concealed,recovery,_,state,source| {
            let mut cursor=None;
            let written=receiver.enqueue_decoded_playback(epoch,pcm,recovery,state,
                |start,written|if written != 0 { cursor=Some(start) });
            let mut hash=Sha256::new();
            for sample in pcm {hash.update(sample.to_le_bytes());}
            rows.push(TraceRow::Publication { t:us(start,at),epoch,cursor,written:written/CHANNELS,
                expected:pcm.len()/CHANNELS,concealed,recovery,buffered:state.buffered,source,
                pcm_sha256:format!("{:x}",hash.finalize()) });
            (written==pcm.len()).then_some(epoch)
        },
    );
}
fn run(units:&[Vec<Packet>], width:usize, protection:u8, fault:Fault)->Counts {
    run_with_trace(units,width,protection,fault,false,false)
}
fn run_with_trace(units:&[Vec<Packet>], width:usize, protection:u8, fault:Fault, trace:bool,candidate:bool)->Counts {
    let mut trace_rows=Vec::with_capacity(if trace {2048} else {0});
    let receiver=paused_capture_sender(); // actual workerless Session, no live socket peer
    let shared=&receiver.inner;
    shared.playout.wide_callback_clock.set_test_enabled(candidate);
    shared.set_peer(Some(Peer { addr:bind(), epoch:[1;16] }));
    shared.stopped.store(false, Ordering::Release);
    receiver.configure_audio_preferences(&"00".repeat(32), &"11".repeat(32), AudioPreferences::default(), true).unwrap();
    let requested=receiver.prepare_audio_preference_edit(AudioPreferenceField::Protection, protection).unwrap();
    let ticket=receiver.mark_audio_preference_storage_unconfirmed(requested.context).unwrap();
    receiver.commit_audio_preferences(requested,ticket).unwrap();
    assert_eq!(receiver.audio_policy_request().protection.strength(),protection);
    let start=shared.start+Duration::from_secs(1);
    let mut decoder=playback(start);
    decoder.set_protection_preference(protection);
    let mut arrivals=Vec::new();let mut omitted=0usize;
    // Same actual native engine-produced 10ms primary bytes for every scenario.
    // Deliberately exclude repeats in this controlled baseline; native history
    // carried in the selected primary is not altered and is counted separately.
    for (slot, records) in units.iter().enumerate() {
        let primary=records.iter().find(|r|r.kind==Kind::Lc3Audio).expect("real primary");
        let mut arrival=slot as u64*10_000+2_000;
        if slot==40||slot==41 {
            match fault { Fault::NetworkDelay(delay)=>arrival+=delay,
                Fault::NetworkMissing=>{omitted+=1;continue;}, _=>{} }
        }
        if slot==40&&fault==Fault::NetworkReorder {arrival+=14_000;}
        if arrival<=END_US {arrivals.push((arrival,slot,primary));}
    }
    arrivals.sort_by_key(|(when,slot,_)|(*when,*slot));
    let interval=width as u64*1_000_000/u64::from(SAMPLE_RATE);
    assert_eq!(interval%TICK_US,0);
    let mut arrival_index=0usize;let mut next_worker=0u64;let mut next_callback=FIRST_CALLBACK_US;
    let mut packets=0usize;let mut late=0usize;let mut callback_count=0u64;let mut missed=0u64;
    let mut wanted=0u64;let mut supplied=0u64;let mut original=0u64;let mut history=0u64;let mut concealed=0u64;let mut source_misses=0u64;
    let mut peak_queue=0usize;let mut worker_late=0u64;let mut callback_late=0u64;
    let mut worker_times=Vec::new();let mut callback_times=Vec::new();
    let mut hash=Sha256::new();let mut pcm=vec![0i16;width*CHANNELS];
    let cpu_before=cpu_ns();let wall=Instant::now();
    for t in (0..=END_US).step_by(TICK_US as usize) {
        let when=at(start,t);
        let tracing=trace && (380_000..=460_000).contains(&t);
        let pending=arrivals.get(arrival_index).is_some_and(|(arrival,_,_)|*arrival<=t);
        let worker_blocked=matches!(fault,Fault::WorkerDelay(delay) if t>=SPIKE_US&&t<SPIKE_US+delay);
        if !worker_blocked && (pending||t>=next_worker) {
            let begin=Instant::now();
            let before=tracing.then(||trace_snapshot(shared,&decoder,start));
            // Receive arrival versus actual worker handling are deliberately
            // separate: delayed worker reads already-queued synthetic packets.
            let scheduled=if pending {next_worker.min(arrivals[arrival_index].0)} else {next_worker};
            worker_late=worker_late.max(t.saturating_sub(scheduled));
            while let Some((arrival,slot,packet))=arrivals.get(arrival_index) {
                if *arrival>t {break}
                let ingest=|d:&mut codec::Playback|d.ingest_record(&packet.body,when,None,false,Some(shared.playback_capacity().1));
                let mut status=ingest(&mut decoder);
                if status==codec::Arrival::SettleBeforeRestart {
                    if tracing {settle_observed(&mut decoder,shared,start,when,1,&mut trace_rows);}
                    else {settle(&mut decoder,shared,when,1);}
                    status=ingest(&mut decoder);
                    assert_ne!(status,codec::Arrival::SettleBeforeRestart);
                }
                if tracing {
                    // Capture final real ingestion classification, not a mock.
                    let standby=status==codec::Arrival::Standby;
                    late+=usize::from(status==codec::Arrival::Late);
                    trace_rows.push(TraceRow::Arrival {t,arrival:*arrival,slot:*slot,status});
                    if standby {settle_observed(&mut decoder,shared,start,when,1,&mut trace_rows);}
                } else {
                    if status==codec::Arrival::Standby {settle(&mut decoder,shared,when,1);}
                    late+=usize::from(status==codec::Arrival::Late);
                }
                arrival_index+=1;packets+=1;
            }
            if tracing {settle_observed(&mut decoder,shared,start,when,4,&mut trace_rows);}
            else {settle(&mut decoder,shared,when,4);}
            let evidence=decoder.take_decode_evidence();
            if tracing {
                for &(sequence,received,due,committed,route,reserved) in &evidence.native_commits {
                    trace_rows.push(TraceRow::Commit {t,sequence,received:us(start,received),
                        due:us(start,due),committed:us(start,committed),route,reserved});
                }
                trace_rows.push(TraceRow::Worker {t,before:before.unwrap(),after:trace_snapshot(shared,&decoder,start)});
            }
            original+=evidence.original_frames;history+=evidence.history_frames;concealed+=evidence.plc_frames;
            source_misses+=evidence.deadline_misses.slots;
            peak_queue=peak_queue.max(shared.playback_capacity().1.route_frames);
            // Same production absolute cutoff/admitted read semantics.
            let wait=crate::decode_read_wait(decoder.next_wake(),when,when);
            next_worker=match wait {crate::ReceiveWait::Repoll=>t+TICK_US,
                crate::ReceiveWait::Read(wait)=>t+wait.as_micros() as u64,
                crate::ReceiveWait::Until(cutoff)=>us(start,cutoff)}.max(t+TICK_US);
            worker_times.push(begin.elapsed().as_nanos() as u64);
        }
        let callback_blocked=matches!(fault,Fault::CallbackDelay(delay) if t>=SPIKE_US&&t<SPIKE_US+delay);
        if !callback_blocked&&t>=next_callback {
            let late_us=t-next_callback;callback_late=callback_late.max(late_us);
            let missed_intervals=late_us/interval;
            missed+=missed_intervals;
            next_callback+=(missed_intervals+1)*interval;
            // Same actual production native core render and demand clock,
            // no fake delivered frames or device/hardware xruns synthesized.
            shared.playback.set_demand_test_time(Some(when));
            if candidate {shared.playout.wide_callback_clock.set_test_time(shared.start,when);}
            let begin=Instant::now();
            let before=tracing.then(||trace_snapshot(shared,&decoder,start));
            let output=receiver.pull_playback_timed(&mut pcm);
            if tracing {
                trace_rows.push(TraceRow::Callback {t,requested:width,furnished:output.samples/CHANNELS,
                    before:before.unwrap(),after:trace_snapshot(shared,&decoder,start)});
            }
            callback_times.push(begin.elapsed().as_nanos() as u64);
            assert!(output.samples<=pcm.len()&&output.samples%CHANNELS==0);
            wanted+=width as u64;supplied+=(output.samples/CHANNELS) as u64;
            callback_count+=1;
            for sample in &pcm {hash.update(sample.to_le_bytes());}
        }
    }
    assert_eq!(arrival_index,arrivals.len(),"all bounded scheduled network arrivals handled");
    let cpu=cpu_ns()-cpu_before;
    let elapsed=wall.elapsed().as_nanos() as u64;
    let evidence=shared.audio_evidence.snapshot(shared);
    let stats=receiver.stats();
    assert_eq!(evidence.render_pcm_frames,supplied);
    assert_eq!(evidence.render_pcm_frames+evidence.render_starved_frames+evidence.render_priming_frames,wanted);
    let counts=Counts {packets,omitted,late,callbacks:callback_count,missed_callbacks:missed,wanted,
        pcm:supplied,starved:evidence.render_starved_frames,priming:evidence.render_priming_frames,
        underruns:stats.playback_underruns,dropped:stats.dropped_playback_frames,
        original,history,concealed,source_misses,peak_queue,
        final_recovery:shared.playout.recovery_frames(),worker_late_us:worker_late,callback_late_us:callback_late,
        pcm_sha256:format!("{:x}",hash.finalize())};
    assert!(counts.original>0&&counts.pcm>0&&counts.callbacks>0);
    eprintln!("VOW_UNDERRUN_BASELINE width={width} protection={protection} fault={fault:?} counts={counts:?} worker_p50_p95_ns={:?} callback_p50_p95_ns={:?} replay_wall_ns={elapsed} replay_thread_cpu_ns={cpu}",
        percentiles(&mut worker_times),percentiles(&mut callback_times));
    if trace {
        assert!(!trace_rows.is_empty() && trace_rows.len() <= 2048);
        for row in &trace_rows {
            eprintln!("VOW_CUSTODY_TRACE width={width} protection={protection} fault={fault:?} row={row:?}");
        }
        eprintln!("VOW_CUSTODY_CASE_COMPLETE width={width} protection={protection} fault={fault:?} rows={}",trace_rows.len());
    }
    shared.set_peer(None);
    counts
}

#[test]
#[ignore="explicit bounded synthetic native baseline; no hardware or live audio"]
fn native_underrun_matrix_synthetic_baseline() {
    let packets=generated_transmissions(100,1,Reports::Clean);
    let faults=[Fault::Clean,Fault::NetworkDelay(2_000),Fault::NetworkDelay(4_000),Fault::NetworkDelay(8_000),
        Fault::NetworkMissing,Fault::NetworkReorder,Fault::WorkerDelay(2_000),Fault::WorkerDelay(4_000),
        Fault::WorkerDelay(8_000),Fault::CallbackDelay(2_000),Fault::CallbackDelay(4_000),Fault::CallbackDelay(8_000)];
    let mut rows=0;
    for width in [96,192,240,480,960]{
        for protection in [0,50,100] {
            for fault in faults {let _=run(&packets,width,protection,fault);rows+=1;}
        }
    }
    assert_eq!(rows,180);
    // A repeated exact scenario checks deterministic frame accounting and PCM,
    // excluding timing observations (wall/thread CPU are measured, not golden).
    let a=run(&packets,192,100,Fault::Clean);let b=run(&packets,192,100,Fault::Clean);
    assert_eq!(a,b);
    eprintln!("VOW_UNDERRUN_BASELINE_COMPLETE rows={rows} repeat=2");
}

#[test]
#[ignore="exact native synthetic custody/deadline trace; no hardware"]
fn native_underrun_large_callback_custody_trace() {
    let packets=generated_transmissions(100,1,Reports::Clean);
    let mut cases=0;
    for width in [480,960] {
        for protection in [0,50,100] {
            for fault in [Fault::Clean,Fault::NetworkDelay(2_000),Fault::NetworkDelay(4_000),
                Fault::NetworkDelay(8_000),Fault::NetworkMissing,Fault::NetworkReorder] {
                let baseline=run(&packets,width,protection,fault);
                let traced=run_with_trace(&packets,width,protection,fault,true,false);
                assert_eq!(baseline,traced,"trace must preserve actual native full PCM/custody behavior");
                cases+=1;
            }
        }
    }
    assert_eq!(cases,36);
    eprintln!("VOW_CUSTODY_TRACE_COMPLETE cases={cases} exact_untraced_pairs={cases}");
}


fn wide_target(width:usize,fault:Fault)->bool {
    width==960 && matches!(fault,Fault::NetworkDelay(_)|Fault::NetworkReorder)
}
fn compare_wide_case(units:&[Vec<Packet>],width:usize,protection:u8,fault:Fault,trace:bool)->(bool,bool) {
    let mut input=Sha256::new();
    for (slot,records) in units.iter().enumerate() {
        let packet=records.iter().find(|p|p.kind==Kind::Lc3Audio).unwrap();
        input.update((slot as u64).to_le_bytes());
        input.update((packet.body.len() as u64).to_le_bytes());
        input.update(&packet.body);
    }
    let input_sha=format!("{:x}",input.finalize());
    let primary42=units[42].iter().find(|p|p.kind==Kind::Lc3Audio).unwrap();
    let source42_sha=format!("{:x}",Sha256::digest(&primary42.body));
    eprintln!("VOW_WIDE_READY_INPUT width={width} protection={protection} fault={fault:?} stream_sha256={input_sha} source42_sha256={source42_sha}");
    eprintln!("VOW_WIDE_READY_ARM_BEGIN width={width} protection={protection} fault={fault:?} candidate=false");
    let before=run_with_trace(units,width,protection,fault,trace,false);
    eprintln!("VOW_WIDE_READY_ARM_BEGIN width={width} protection={protection} fault={fault:?} candidate=true");
    let after=run_with_trace(units,width,protection,fault,trace,true);
    let target=wide_target(width,fault);
    // Non-target paths must be bit-identical including native PCM. For the 12
    // reproduced glitches, the authentic source intentionally replaces former
    // silence; same packet/source accounting and zero additional damage.
    let source_equal=before.packets==after.packets && before.omitted==after.omitted
        && before.late==after.late && before.original==after.original
        && before.history==after.history && before.concealed==after.concealed
        && before.source_misses==after.source_misses && before.callbacks==after.callbacks
        && before.missed_callbacks==after.missed_callbacks && before.wanted==after.wanted
        && before.priming==after.priming;
    let exact=before==after;
    let fixed=target && source_equal && before.underruns>0 && before.starved>0
        && after.underruns==0 && after.starved==0 && after.dropped<=before.dropped;
    let pass=if target {fixed}else{exact};
    eprintln!("VOW_WIDE_READY_CASE width={width} protection={protection} fault={fault:?} target={target} exact={exact} source_equal={source_equal} fixed={fixed} pass={pass}");
    (target,pass)
}
#[test]
#[ignore="private matched native candidate qualification, no audio device"]
fn native_wide_callback_ready_deadline_matrix() {
    let packets=generated_transmissions(100,1,Reports::Clean);
    let faults=[Fault::Clean,Fault::NetworkDelay(2_000),Fault::NetworkDelay(4_000),Fault::NetworkDelay(8_000),
        Fault::NetworkMissing,Fault::NetworkReorder,Fault::WorkerDelay(2_000),Fault::WorkerDelay(4_000),
        Fault::WorkerDelay(8_000),Fault::CallbackDelay(2_000),Fault::CallbackDelay(4_000),Fault::CallbackDelay(8_000)];
    let (mut cases,mut targets,mut failures)=(0usize,0usize,0usize);
    for width in [96,192,240,480,960] {for protection in [0,50,100] {for fault in faults {
        let (target,pass)=compare_wide_case(&packets,width,protection,fault,false);
        cases+=1;targets+=usize::from(target);failures+=usize::from(!pass);
    }}}
    for _ in 0..2 {let (_,pass)=compare_wide_case(&packets,192,100,Fault::Clean,false);
        cases+=1;failures+=usize::from(!pass);}
    eprintln!("VOW_WIDE_READY_MATRIX_COMPLETE cases={cases} targets={targets} failures={failures}");
    assert_eq!((cases,targets,failures),(182,12,0));
}

#[test]
#[ignore="private matched native custody and exact source PCM hashes"]
fn native_wide_callback_ready_deadline_trace() {
    let packets=generated_transmissions(100,1,Reports::Clean);
    let (mut cases,mut targets,mut failures)=(0usize,0usize,0usize);
    for width in [480,960] {for protection in [0,50,100] {for fault in
        [Fault::Clean,Fault::NetworkDelay(2_000),Fault::NetworkDelay(4_000),
         Fault::NetworkDelay(8_000),Fault::NetworkMissing,Fault::NetworkReorder] {
        let (target,pass)=compare_wide_case(&packets,width,protection,fault,true);
        cases+=1;targets+=usize::from(target);failures+=usize::from(!pass);
    }}}
    eprintln!("VOW_WIDE_READY_TRACE_COMPLETE cases={cases} targets={targets} failures={failures}");
    assert_eq!((cases,targets,failures),(36,12,0));
}
