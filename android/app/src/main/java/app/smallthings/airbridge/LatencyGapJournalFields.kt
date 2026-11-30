package app.smallthings.airbridge

// The deployed journal reader accepts 8,192 bytes including the companion row header.
internal const val LATENCY_GAP_PART_BYTES = 6_800

/**
 * Gap journal format v1. One field holds cumulative counts, another the open
 * episode, and a third any completed episodes, separated by `|`. Times are in ns.
 * A single `-` denotes an absent value. Each tuple preserves its field positions.
 *
 *     stats   = eligible,fresh,noScope,noObservation,expired,futureOrigin,started,dropped
 *     episode = id/scope/previous/first/last/missingPolls/firstMissingReceipt/end/endedAt/recovery
 *     scope   = session,epoch,route
 *     receipt = pollTime:scope:deviceEvent:sourceEvent:origin:expiresAt
 *     poll    = pollTime:state
 *
 * Previous, firstMissingReceipt and recovery are receipts. First and last give
 * missing poll times and reasons. The first missing poll with a native reading
 * supplies firstMissingReceipt, even if the final poll lacked one. End uses its
 * enum name. IDs are unsigned decimal. Origin is nominal local presentation on
 * receive and earliest mapped presentation on send. Bounds stay in the normal
 * latency fields. Each payload begins with a direction-prefixed field and contains
 * only ASCII. The first payload carries the totals and optional open episode.
 * Completed episodes stay intact, in order, across at most two parts per direction.
 * The caller supplies the checkpoint and part identity and the journal line ending.
 */
internal fun LatencyGapSnapshot.fieldParts(direction: LatencyDirection): List<String> = buildList {
    val prefix = if (direction == LatencyDirection.RECEIVE) " receive_gap_" else " send_gap_"
    val doneKey = prefix + "done="
    val part = StringBuilder().apply {
        append(prefix).append("stats_v1=")
        with(totals) {
            append(eligiblePolls).append(',').append(freshPolls).append(',')
            append(noScopePolls).append(',').append(noObservationPolls).append(',')
            append(expiredPolls).append(',').append(futureOriginPolls).append(',')
            append(started).append(',').append(dropped)
        }
        open?.let {
            append(prefix).append("open=")
            appendEpisode(it)
        }
    }
    var separator = doneKey
    for (episode in completed) {
        val tuple = buildString { appendEpisode(episode) }
        if (part.length + separator.length + tuple.length > LATENCY_GAP_PART_BYTES) {
            add(part.toString())
            part.setLength(0)
            separator = doneKey
        }
        part.append(separator).append(tuple)
        separator = "|"
    }
    add(part.toString())
}

private fun StringBuilder.appendEpisode(episode: LatencyGapEpisode) = with(episode) {
    append(id.toULong()).append('/')
    appendScope(scope)
    append('/')
    appendReceipt(previous)
    append('/')
    appendPoll(first)
    append('/')
    appendPoll(last)
    append('/').append(missingPolls).append('/')
    appendReceipt(firstMissingReceipt)
    append('/').append(end?.name ?: "-").append('/')
    if (endedAtNs == null) append('-') else append(endedAtNs)
    append('/')
    appendReceipt(recovery)
}

private fun StringBuilder.appendScope(scope: LatencyScope?) {
    if (scope == null) {
        append('-')
        return
    }
    append(scope.session.toULong()).append(',').append(scope.epoch.toULong())
        .append(',').append(scope.route.toULong())
}

private fun StringBuilder.appendReceipt(receipt: LatencyReceiptAtPoll?) {
    if (receipt == null) {
        append('-')
        return
    }
    val reading = receipt.reading
    append(receipt.atNs).append(':')
    appendScope(reading.event.scope)
    append(':').append(reading.event.id.toULong()).append(':').append(reading.event.sourceTime.toULong())
    append(':').append(reading.originNs).append(':').append(reading.expiresAtNs)
}

private fun StringBuilder.appendPoll(poll: LatencyGapPoll) {
    val state = when (poll.state) {
        LatencyGapState.NO_SCOPE -> "noscope"
        LatencyGapState.NO_OBSERVATION -> "empty"
        LatencyGapState.EXPIRED -> "expired"
        LatencyGapState.ORIGIN_AFTER_POLL -> "future"
    }
    append(poll.atNs).append(':').append(state)
}
