#[derive(Clone, Copy)]
enum LatencyDirection {
    Receive,
    Send,
}

// Scope is always the first three longs, including active routes without a reading.
// IDs are opaque bit patterns. Durations and absolute local times must fit a JVM long.
fn latency_snapshot_fields(snapshot: LatencySnapshot, direction: LatencyDirection) -> Vec<jlong> {
    let scope = snapshot.scope;
    let mut fields = Vec::with_capacity(9);
    fields.extend([
        scope.session as jlong,
        scope.epoch as jlong,
        scope.route as jlong,
    ]);
    let Some(observation) = snapshot.observation else {
        return fields;
    };
    let event = observation.event;
    let origin = match (direction, event.origin) {
        (LatencyDirection::Receive, LatencyOrigin::PresentedAt(time))
        | (LatencyDirection::Send, LatencyOrigin::MappedEarliest(time)) => time,
        _ => return fields,
    };
    let reading = observation.reading;
    if let (Ok(origin), Ok(lower), Ok(upper), Ok(expires)) = (
        jlong::try_from(origin),
        jlong::try_from(reading.bounds.lower_ns),
        jlong::try_from(reading.bounds.upper_ns),
        jlong::try_from(reading.expires_at_ns),
    ) {
        fields.extend([
            event.id as jlong,
            event.source_time as jlong,
            origin,
            lower,
            upper,
            expires,
        ]);
    }
    fields
}
