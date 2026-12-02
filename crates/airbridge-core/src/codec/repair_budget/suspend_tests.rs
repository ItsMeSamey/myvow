fn paired(start: Instant, active_ms: u64, age_ms: u64) -> Time {
    Time::model(at(start,active_ms)).with_age(Stamp::from(at(start,age_ms)))
}

#[test]
fn no_new_report_suspend_expires_every_measured_spend_without_spending_base_savings() {
    let start = Instant::now();
    for (age_ms, first, second) in [(800,true,true),(1009,true,true),(1010,true,false),
        (1259,true,false),(1260,false,false),(10_000,false,false)] {
        let mut budget = funded_lower_source(start);
        budget.base_credit = 0;
        budget.observed.credit = 1000;
        let now = paired(start,760,age_ms);
        assert_eq!(budget.admit(now,1,40,100,40),first,"{age_ms}");
        assert_eq!(budget.can_repeat(now,100),first,"{age_ms}");
        assert_eq!(budget.can_repeat_again(now,100),second,"{age_ms}");
        let called = std::cell::Cell::new(false);
        assert_eq!(budget.spend_repeat(now,100,|| {called.set(true); true}),first);
        assert_eq!(called.get(),first);
        budget.sent(now,1,40,0,40);
        assert_eq!(budget.observed.allowance(now,Duration::ZERO).is_some(),first);
        if !first {
            assert_eq!(budget.observed.credit,0);
            assert_eq!(budget.measured_time_left,Duration::ZERO);
            budget.base_credit=100;
            assert!(budget.can_repeat(now,100),"actual codec savings survive evidence expiry");
        }
    }
}

#[test]
fn unknown_future_and_expired_capacity_never_grant_measured_permission() {
    let start=Instant::now();
    for mode in 0..3 {
        let mut budget=funded_lower_source(start);
        budget.base_credit=0;
        budget.observed.credit=1000;
        let mut now=paired(start,760,800);
        match mode {
            0=>now.age=None,
            1=>now.age=Some(Stamp::from(at(start,509))),
            _=>{
                now=paired(start,760,5500);
                budget.observed.report.as_mut().unwrap().received_at=Stamp::from(at(start,5490));
            }
        }
        assert!(!budget.can_repeat(now,100));
        assert!(!budget.can_repeat_again(now,100));
        assert!(!budget.admit(now,1,40,100,40));
        assert!(!budget.spend_repeat(now,100,||panic!("invalid evidence reached handoff")));
    }
    let mut budget=funded_lower_source(start);
    let resumed=paired(start,760,10_000);
    assert!(!budget.feedback_received(resumed,Stamp::from(at(start,750)),750,Some(RTT)));
    assert!(budget.feedback_received(resumed,resumed.age.unwrap(),750,Some(RTT)));
    assert!(budget.observed.capacity.is_none(),"fresh report alone cannot restore old capacity");
}

#[test]
fn evidence_age_never_replaces_the_active_byte_denominator() {
    let start=Instant::now();
    let run=|age_ms| {
        let mut observed=ObservedRate::default();
        observed.feedback(paired(start,0,0),Stamp::from(start),0,Some(RTT));
        observed.primary_bytes=4000;
        observed.source_time=Duration::from_millis(250);
        observed.feedback(paired(start,250,age_ms),Stamp::from(at(start,age_ms)),0,Some(RTT));
        assert_eq!(observed.report.unwrap().at,at(start,250));
        observed.previous_clean.unwrap().bytes_per_sec
    };
    assert_eq!(run(250),16_000);
    assert_eq!(run(500),16_000);
}

#[test]
fn prior_pairing_keeps_its_original_inclusive_boundary_but_spending_does_not() {
    let start=Instant::now();
    for (age_ms,paired_window) in [(750,true),(751,false)] {
        let mut observed=ObservedRate::default();
        observed.feedback(paired(start,0,0),Stamp::from(start),0,Some(RTT));
        observed.primary_bytes=12_000;
        observed.source_time=Duration::from_millis(750);
        observed.feedback(paired(start,750,age_ms),Stamp::from(at(start,age_ms)),0,Some(RTT));
        assert_eq!(observed.previous_clean.is_some(),paired_window);
    }
    let mut budget=funded_lower_source(start);
    budget.base_credit=0;
    assert!(!budget.can_repeat(paired(start,760,1260),1));
}
