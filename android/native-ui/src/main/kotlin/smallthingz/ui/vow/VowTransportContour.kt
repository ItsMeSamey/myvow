package smallthingz.ui.vow

import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.asin
import kotlin.math.ceil
import kotlin.math.floor
import kotlin.math.sqrt

internal data class TransportLane(val start: Int, val end: Int) {
    val width get() = end - start
}

internal data class TransportBand(val side: Int, val innerRadius: Float, val outerRadius: Float) {
    fun arcSweep(halfStrip: Float): Float =
        (asin((halfStrip / innerRadius).coerceIn(0f, 1f)) * 360.0 / PI).toFloat()
}

/** The end repeats the playback radius and joins the shorter rail with tangent fillets. */
internal class TransportEndCap(val radius: Float, halfStrip: Float, shoulder: Float) {
    val filletRadius = minOf(shoulder, halfStrip / 2f)
    val filletY = halfStrip - filletRadius
    private val centerDistance = radius - filletRadius
    val filletX = sqrt(centerDistance * centerDistance - filletY * filletY)
    val joinAngle = (asin(filletY / centerDistance) * 180.0 / PI).toFloat()
    private val joinY = radius * filletY / centerDistance

    fun contains(x: Float, y: Float): Boolean {
        val height = abs(y)
        val inFillet = height > joinY
        val dx = (if (inFillet) x - filletX else x).coerceAtLeast(0f)
        val dy = if (inFillet) height - filletY else height
        val r = if (inFillet) filletRadius else radius
        return dx * dx + dy * dy < r * r
    }
}

internal data class TransportCircles(
    val centerX: Float,
    val centerY: Float,
    val primaryRadius: Float,
    val halfStrip: Float,
    val primaryIndex: Int,
    val bands: List<TransportBand?>,
    val endCap: TransportEndCap,
) {
    fun ownerAt(x: Float, y: Float): Int? {
        val dx = x - centerX
        val dy = y - centerY
        val distanceSquared = dx * dx + dy * dy
        if (distanceSquared < primaryRadius * primaryRadius) return primaryIndex
        if (abs(dy) > halfStrip) return null
        val side = if (dx < 0f) -1 else 1
        val index = bands.indexOfFirst { band ->
            band != null && band.side == side && distanceSquared >= band.innerRadius * band.innerRadius &&
                distanceSquared < band.outerRadius * band.outerRadius
        }
        if (index < 0) return null
        if (index == 0 || index == bands.lastIndex) {
            val band = bands[index] ?: return null
            val capCenter = band.outerRadius - endCap.radius
            if (!endCap.contains(abs(dx) - capCenter, dy)) return null
        }
        return index
    }

    /** An arc can enter a neighboring rectangular lane near the strip's top and bottom. */
    fun bounds(index: Int, lane: TransportLane): TransportLane {
        val band = bands[index] ?: return lane
        val innerAtStripEdge = sqrt(band.innerRadius * band.innerRadius - halfStrip * halfStrip)
        return if (band.side < 0) {
            TransportLane(lane.start, maxOf(lane.end, floor(centerX - innerAtStripEdge).toInt() + 1))
        } else {
            TransportLane(minOf(lane.start, ceil(centerX + innerAtStripEdge).toInt() - 1), lane.end)
        }
    }
}

/** Full playback disk and successive annuli with the same center and equatorial strip. */
internal fun transportCircles(
    lanes: List<TransportLane>,
    primaryIndex: Int,
    height: Int,
    stripHeight: Int,
    shoulder: Float,
): TransportCircles? {
    val primary = lanes.getOrNull(primaryIndex) ?: return null
    val radius = minOf(primary.width, height) / 2f
    if (radius <= 0f) return null

    val center = primary.start + primary.width / 2f
    val bands = lanes.mapIndexed { index, lane ->
        when {
            index == primaryIndex -> null
            index < primaryIndex -> TransportBand(
                -1, if (index + 1 == primaryIndex) radius else center - lane.end, center - lane.start,
            )
            else -> TransportBand(
                1, if (index - 1 == primaryIndex) radius else lane.start - center, lane.end - center,
            )
        }
    }
    val halfStrip = minOf(stripHeight / 2f, radius - minOf(shoulder, radius * .35f))
    val endCap = TransportEndCap(radius, halfStrip, shoulder)
    return TransportCircles(center, height / 2f, radius, halfStrip, primaryIndex, bands, endCap)
}
