package app.smallthings.airbridge

import android.content.Intent

internal const val SAMPLE_RATE = 48_000
internal const val CHANNELS = 2
internal const val PACKET_FRAMES = 120
internal const val DEFAULT_PORT = 49760
internal const val JITTER_PACKETS = 2
internal const val DEFAULT_SEND = false
internal const val DEFAULT_RECEIVE = true

internal enum class AudioSource { MICROPHONE, PLAYBACK }
internal enum class Phase { IDLE, STARTING, WAITING, CONNECTED, STOPPING, ERROR }

internal enum class ListenerPhase { STOPPED, STARTING, LISTENING, STOPPING }

internal data class SessionPlan(
    val source: AudioSource?,
    val receive: Boolean,
    val peerName: String = "",
)

// The native reservation and the one-use projection grant stay in memory.
internal class StartRequest(
    val plan: SessionPlan,
    val reservation: String,
    val projectionGrant: Intent?,
)

internal sealed interface RouteChange {
    class Send(val source: AudioSource?, val projectionGrant: Intent? = null) : RouteChange
    class Receive(val enabled: Boolean) : RouteChange
}

internal data class BridgeSnapshot(
    val phase: Phase = Phase.IDLE,
    val plan: SessionPlan? = null,
    val stats: NativeStats? = null,
    val waitingForAudio: Boolean = false,
    val routePending: Boolean = false,
    val error: String? = null,
    val listener: ListenerPhase = ListenerPhase.STOPPED,
) {
    val running: Boolean
        get() = phase == Phase.STARTING || phase == Phase.WAITING ||
            phase == Phase.CONNECTED || phase == Phase.STOPPING
}

/** In-process state, read and updated on the main thread. */
internal object BridgeRuntime {
    var pending: StartRequest? = null
    var changeRoute: ((RouteChange) -> Unit)? = null
    var discovery: DiscoveryController? = null
    var incoming: DiscoveryController.Event? = null
    var snapshot = BridgeSnapshot()
        private set

    private val listeners = mutableSetOf<(BridgeSnapshot) -> Unit>()
    private val discoveryEvents = ArrayDeque<DiscoveryController.Event>()

    fun queueDiscoveryEvent(event: DiscoveryController.Event) {
        if (discoveryEvents.size == 32) {
            val dropped = discoveryEvents.removeFirst()
            if (dropped.reservation.isNotEmpty()) NativeBridge.discardDiscovered(dropped.reservation)
        }
        discoveryEvents.addLast(event)
    }

    fun clearDiscoveryEvents(): List<DiscoveryController.Event> =
        discoveryEvents.toList().also { discoveryEvents.clear() }

    fun observe(listener: (BridgeSnapshot) -> Unit) {
        listeners.add(listener)
        listener(snapshot)
    }

    fun remove(listener: (BridgeSnapshot) -> Unit) {
        listeners.remove(listener)
    }

    fun publish(next: BridgeSnapshot) {
        snapshot = next
        listeners.toList().forEach { it(next) }
    }
}

internal data class NearbyDevice(val id: String, val name: String)

internal data class IncomingOffer(val id: String, val deviceName: String)

internal data class DiscoveryUi(
    val devices: List<NearbyDevice> = emptyList(),
    val incoming: IncomingOffer? = null,
    val outgoingName: String? = null,
    val connectingName: String? = null,
    val error: String? = null,
)
