package app.smallthings.airbridge

import android.content.Intent
import java.io.IOException
import java.util.concurrent.ThreadLocalRandom
import java.util.concurrent.atomic.AtomicReference

internal const val SAMPLE_RATE = 48_000
internal const val DEFAULT_PORT = 49760
internal const val DEFAULT_SEND = false
internal const val DEFAULT_RECEIVE = true

internal enum class AudioSource { MICROPHONE, PLAYBACK }
internal enum class Phase { IDLE, STARTING, WAITING, CONNECTED, STOPPING, ERROR }

internal enum class ListenerPhase { STOPPED, STARTING, LISTENING, STOPPING }

internal data class SessionPlan(
    val source: AudioSource?,
    val receive: Boolean,
    val peerName: String = "",
) {
    fun withRoute(change: RouteChange): SessionPlan = when (change) {
        is RouteChange.Send -> copy(source = change.source)
        is RouteChange.Receive -> copy(receive = change.enabled)
    }
}

/** Live ownership of one selected peer. Restart recovery stores only an authenticated selection. */
internal class DesiredLink(val device: NearbyDevice, var plan: SessionPlan, val initiated: Boolean, var agreed: Boolean) {
    val commandId: String = java.util.UUID.randomUUID().toString()
    var restoredCapturePending = false
    var restartRetired = false
    private val firstDelay = if (initiated) 500L else 1_700L
    private var delay = firstDelay
    private var connectedAt: Long? = null
    private var discoveryRefreshAt = 0L
    private var discoveryRefreshDelay = FIRST_DISCOVERY_REFRESH_MS
    var transportStable = false
        private set
    var retiredAudioSession = 0L
    var retryAt = 0L
        private set

    fun retryLater(now: Long) {
        retryAt = now + delay + ThreadLocalRandom.current().nextLong(150L)
        delay = (delay * 2).coerceAtMost(MAX_RETRY_MS)
    }

    fun prepareRecoveryOffer(now: Long, refresh: () -> Unit, devices: () -> List<NearbyDevice>): NearbyDevice? {
        if (now < retryAt) return null
        val refreshFailure = try {
            refreshRecoveryDiscovery(now, refresh)
            null
        } catch (failure: IOException) {
            failure
        }
        // Browsing is asynchronous. A failed refresh can leave a usable selected peer in the cache.
        val peer = devices().firstOrNull { it.id == device.id }
        if (peer == null) {
            if (refreshFailure != null) throw refreshFailure
            return null
        }
        retryLater(now)
        return peer
    }

    /** A missing peer may reappear before this deadline: the native discovery signal
     * still wakes the current listener immediately. This is only the next timed turn.
     * A pending offer's own stagger remains authoritative. */
    fun nextRecoveryCheckAt(now: Long): Long? = when {
        retryAt > now -> retryAt
        discoveryRefreshAt > now -> discoveryRefreshAt
        else -> null
    }

    fun refreshRecoveryDiscovery(now: Long, refresh: () -> Unit) {
        if (now < discoveryRefreshAt) return
        discoveryRefreshAt = now + discoveryRefreshDelay
        discoveryRefreshDelay = (discoveryRefreshDelay * 2).coerceAtMost(MAX_RETRY_MS)
        refresh()
    }

    /** Report recovery once per stretch of continuously authenticated connectivity. */
    fun observeTransport(now: Long, connected: Boolean): Boolean {
        if (!connected) {
            connectedAt = null
            transportStable = false
            return false
        }
        val since = connectedAt ?: now.also { connectedAt = it }
        if (transportStable || now - since < STABLE_LINK_MS) return false
        transportStable = true
        delay = firstDelay
        retryAt = 0
        discoveryRefreshAt = 0
        discoveryRefreshDelay = FIRST_DISCOVERY_REFRESH_MS
        return true
    }

    private companion object {
        const val FIRST_DISCOVERY_REFRESH_MS = 1_000L
        const val MAX_RETRY_MS = 8_000L
        const val STABLE_LINK_MS = 5_000L
    }
}

// The native reservation and the one-use projection grant stay in memory.
internal class StartRequest(
    val plan: SessionPlan,
    val reservation: String,
    val projectionGrant: Intent?,
    val desired: DesiredLink,
)

internal data class SendControlAvailability(val enabled: Boolean, val sending: Boolean, val capturePaused: Boolean) {
    fun acceptsToggle(enable: Boolean): Boolean = enabled && (!enable || !capturePaused)
    val codecEnabled: Boolean get() = enabled && sending
    val sourceEnabled: Boolean get() = codecEnabled && !capturePaused
}

internal enum class AudioRoute(val wire: Int) { SEND(0), RECEIVE(1) }

internal enum class AudioRouteIntent(val wire: Int, val enabled: Boolean, val isRemembered: Boolean) {
    STOP_LIVE(0, false, false),
    START_LIVE(1, true, false),
    REMEMBER_OFF(2, false, true),
    REMEMBER_ON(3, true, true);

    companion object {
        fun live(enabled: Boolean) = if (enabled) START_LIVE else STOP_LIVE
        fun remembered(enabled: Boolean) = if (enabled) REMEMBER_ON else REMEMBER_OFF
        fun fromWire(wire: Long) = entries.firstOrNull { it.wire.toLong() == wire }
    }
}

internal data class AudioRouteRequest(
    val id: Long,
    val route: AudioRoute,
    val intent: AudioRouteIntent,
    val handle: Long = 0,
    val owner: DesiredLink? = null,
    val revision: Any? = null,
) {
    val enabled get() = intent.enabled

    fun permitsChoice(currentRevision: Any, explicitlyOff: Boolean): Boolean =
        revision === currentRevision && (intent != AudioRouteIntent.START_LIVE || !explicitlyOff)
}

/** Retain a delivered Send request while an interrupted socket still owns it. */
internal class RemoteSendRequestState {
    var pending: AudioRouteRequest? = null
        private set
    var visible: AudioRouteRequest? = null
        private set

    fun record(request: AudioRouteRequest) {
        pending = request
    }

    fun refresh(
        isPending: (AudioRouteRequest) -> Boolean,
        isCurrent: (AudioRouteRequest) -> Boolean,
    ): Boolean {
        pending = pending?.takeIf(isPending)
        val nextVisible = pending?.takeIf(isCurrent)
        val changed = visible !== nextVisible
        visible = nextVisible
        return changed
    }

    fun reset() {
        pending = null
        visible = null
    }
}

internal enum class ClientErrorSource { ACTION, LINK, SELECTION, CAPTURE_REVIEW, SEND, RECEIVE, PEER_SEND, PEER_RECEIVE, PREFERENCES }

internal val AudioRoute.peerErrorSource: ClientErrorSource
    get() = if (this == AudioRoute.SEND) ClientErrorSource.PEER_SEND else ClientErrorSource.PEER_RECEIVE

/** Keep an actionable route failure while recovery or an unrelated route is still in progress. */
internal class ClientErrors {
    private val errors = linkedMapOf<String, MutableMap<ClientErrorSource, String>>()
    var visible: Map<String, String> = emptyMap()
        private set

    fun clear(deviceId: String) {
        if (errors.remove(deviceId) != null) refresh()
    }

    fun update(deviceId: String, source: ClientErrorSource, message: String?): Boolean {
        if (errors[deviceId]?.get(source) == message) return false
        val existing = errors.remove(deviceId) ?: mutableMapOf()
        if (message == null) existing.remove(source) else existing[source] = message
        if (existing.isNotEmpty()) errors[deviceId] = existing
        if (errors.size > 32) errors.remove(errors.keys.first())
        refresh()
        return true
    }

    private fun refresh() {
        visible = errors.mapValues { (_, notices) ->
            ClientErrorSource.entries.mapNotNull(notices::get).distinct().joinToString("\n")
        }
    }
}

/** The service can synchronize peer routes automatically as well as at the user's request. */
internal class PeerRouteFeedback {
    data class Update(val route: AudioRoute, val ticket: Long, val message: String?)

    private enum class Progress { QUEUED, SUBMITTED, FINISHED }

    private class Request(val intent: AudioRouteIntent, val ticket: Long, val submitBy: Long) {
        var progress = Progress.QUEUED
    }

    private val userRequests = mutableMapOf<AudioRoute, Request>()
    private val liveRequests = mutableMapOf<AudioRoute, AudioRouteIntent>()
    val hasPending: Boolean get() = userRequests.values.any { it.progress != Progress.FINISHED }
    val hasWork: Boolean get() = hasPending || liveRequests.isNotEmpty()

    fun queue(
        route: AudioRoute,
        intent: AudioRouteIntent,
        ticket: Long,
        now: Long,
        send: ((AudioRouteIntent) -> Boolean)? = null,
    ) {
        require(intent.isRemembered)
        liveRequests.remove(route)
        userRequests[route] = Request(intent, ticket, now + REQUEST_TIMEOUT_MS)
        if (send != null) submit(route, send)
    }

    // A live change must never replace an outstanding durable transaction,
    // even if the live route now points in the opposite direction.
    fun mayAdvertise(route: AudioRoute, enabled: Boolean): Boolean {
        val request = userRequests[route] ?: return true
        return request.progress == Progress.FINISHED && request.intent.enabled != enabled
    }

    fun advertise(route: AudioRoute, enabled: Boolean, send: (AudioRouteIntent) -> Boolean) {
        liveRequests[route] = AudioRouteIntent.live(enabled)
        submitLive(route, send)
    }

    fun submitLive(route: AudioRoute, send: (AudioRouteIntent) -> Boolean) {
        val intent = liveRequests[route] ?: return
        val request = userRequests[route]
        if (request != null && request.progress != Progress.FINISHED) return
        if (!mayAdvertise(route, intent.enabled) || send(intent)) liveRequests.remove(route)
    }

    fun submit(route: AudioRoute, send: (AudioRouteIntent) -> Boolean) {
        val request = userRequests[route] ?: return
        if (request.progress == Progress.QUEUED && send(request.intent)) request.progress = Progress.SUBMITTED
    }

    fun observe(route: AudioRoute, status: Int, now: Long): Update? {
        val request = userRequests[route] ?: return null
        if (request.progress == Progress.FINISHED) return null
        if (status == DISCONNECTED) request.progress = Progress.QUEUED
        val submitted = request.progress == Progress.SUBMITTED
        // A submitted transaction uses the native expiry, including a consent dialog already on the peer.
        val awaiting = if (submitted) status == PENDING else now < request.submitBy
        if (awaiting) return null
        // Keep the terminal value to suppress an unsolicited advertisement of the same route.
        request.progress = Progress.FINISHED
        val message = when {
            submitted && status == APPLIED -> null
            submitted && status == REJECTED -> "The other device could not apply the audio change."
            submitted && status == IDLE -> "The audio change could not be confirmed."
            else -> "The other device did not answer the audio request."
        }
        return Update(route, request.ticket, message)
    }

    fun replaceSession() {
        for (request in userRequests.values) {
            if (request.progress == Progress.SUBMITTED) request.progress = Progress.QUEUED
        }
    }

    fun reset() {
        userRequests.clear()
        liveRequests.clear()
    }

    private companion object {
        const val IDLE = 0
        const val PENDING = 1
        const val APPLIED = 2
        const val REJECTED = 3
        const val DISCONNECTED = 5
        const val REQUEST_TIMEOUT_MS = 60_000L
    }
}

internal sealed interface RouteChange {
    val intent: AudioRouteIntent
    class Send(
        val source: AudioSource?,
        val projectionGrant: Intent? = null,
        val remoteRequest: AudioRouteRequest? = null,
        override val intent: AudioRouteIntent = AudioRouteIntent.live(source != null),
        val rememberSource: Boolean = false,
        val consentRevision: Any? = null,
    ) : RouteChange
    class Receive(val enabled: Boolean, override val intent: AudioRouteIntent = AudioRouteIntent.live(enabled)) : RouteChange
}

/** A running stream keeps its token until that side of the audio route is reopened. */
internal class LatencyRoutes(val receive: Any = Any(), val send: Any = Any()) {
    fun playbackChanged() = LatencyRoutes(send = send)
    fun captureChanged() = LatencyRoutes(receive = receive)
}

internal data class BridgeSnapshot(
    val phase: Phase = Phase.IDLE,
    val plan: SessionPlan? = null,
    val stats: NativeStats? = null,
    val appliedLatencyRoutes: LatencyRoutes? = null,
    val sampledLatencyRoutes: LatencyRoutes? = null,
    val metricPollTime: MetricPollTime? = null,
    val waitingForAudio: Boolean = false,
    val playbackOpening: Boolean = false,
    val playbackOpeningVisible: Boolean = false,
    val pendingRoutePlan: SessionPlan? = null,
    val discoveryError: String? = null,
    val listener: ListenerPhase = ListenerPhase.STOPPED,
    val remoteMedia: RemoteMediaState = RemoteMediaState.Empty,
    // Each media link has its own player IDs and seek tokens.
    val remoteMediaOwner: RemoteMediaLink? = null,
    val recovering: Boolean = false,
    val remoteSendRequest: AudioRouteRequest? = null,
    val peerRoutePending: Boolean = false,
    val recoveringMedia: RecoveringMediaPresentation? = null,
    val routeSession: Any? = null,
    val streams: StreamInventory = StreamInventory(),
) {
    val routePending: Boolean get() = pendingRoutePlan != null
    fun ownsCaptureConsent(
        session: Any?,
        revision: Any?,
        currentRevision: Any,
        remote: AudioRouteRequest?,
    ): Boolean = session != null && routeSession === session && revision === currentRevision &&
        (remote == null || remoteSendRequest === remote)

    fun withStatusObservation(
        status: NativeStats,
        routes: LatencyRoutes,
        poll: MetricPollTime,
        waitingForAudio: Boolean,
        recovering: Boolean,
        waitingOnSpeaker: Boolean,
    ): BridgeSnapshot = copy(
        phase = if (status.peer == null) Phase.WAITING else Phase.CONNECTED,
        stats = status,
        sampledLatencyRoutes = routes,
        metricPollTime = poll,
        waitingForAudio = waitingForAudio,
        recovering = recovering,
        playbackOpeningVisible = waitingOnSpeaker && controlsPlan?.receive == true,
    )

    fun capturePausedFor(deviceId: String, selectedDeviceId: String?): Boolean =
        deviceId == selectedDeviceId && running && plan != null && stats?.receiveOnly == true

    val canStartApprovedCapture: Boolean
        get() = phase == Phase.CONNECTED && !recovering && !routePending &&
            stats?.receiveOnly != true && plan != null && plan.source == null
    val canCancelOpeningPlayback: Boolean get() = playbackOpening && phase == Phase.WAITING && !routePending
    val controlsPlan: SessionPlan? get() = pendingRoutePlan ?: if (playbackOpening) plan?.copy(receive = true) else plan

    private val hasConnectedStats: Boolean get() = phase == Phase.CONNECTED && !recovering && stats?.peer != null

    val receiveLatencyRoute: Any?
        get() = appliedLatencyRoutes?.receive?.takeIf {
            hasConnectedStats && plan?.receive == true && controlsPlan?.receive == true && it === sampledLatencyRoutes?.receive
        }

    val sendLatencyRoute: Any?
        get() = appliedLatencyRoutes?.send?.takeIf {
            hasConnectedStats && stats?.receiveOnly != true && plan?.source != null && controlsPlan?.source == plan.source && it === sampledLatencyRoutes?.send
        }

    val running: Boolean
        get() = phase == Phase.STARTING || phase == Phase.WAITING ||
            phase == Phase.CONNECTED || phase == Phase.STOPPING
}

/** One observed receive-only route on the selected peer. */
internal class ReceiveDiagnosticRoute(val peer: DesiredLink, val output: Any)

/** In-process state, read and updated on the main thread. */
internal object BridgeRuntime {
    val linkEnds = LinkEndHistory()
    var listenerOwner: Any? = null
    // A boot listener owns discovery only, until a resumed activity takes over.
    var openBootListener: (() -> Unit)? = null
    // Holds only the live inbound offer for which the UI launched an Android capture prompt.
    var consentOfferId: String? = null
        private set

    fun holdIncomingConsent(offerId: String?) {
        consentOfferId = offerId?.takeIf { incoming?.id == it }
    }

    fun releaseListenerOwner(owner: Any, pendingConsentOffer: String?): Boolean {
        if (listenerOwner !== owner) return false
        listenerOwner = null
        holdIncomingConsent(pendingConsentOffer)
        return true
    }

    val needsListener: Boolean
        get() = openBootListener != null || listenerOwner != null || desiredLink != null ||
            (consentOfferId != null && incoming?.id == consentOfferId)

    @Volatile var desiredLink: DesiredLink? = null
        set(selected) {
            if (field === selected) return
            receiveDiagnosticRoute = null
            field = selected
            retireMediaOwner()
        }
    // Only the service publishes eligible routes. Exports on the I/O worker
    // compare this token by identity, including after a return to the same peer.
    @Volatile var receiveDiagnosticRoute: ReceiveDiagnosticRoute? = null
        private set

    fun updateReceiveDiagnosticRoute(peer: DesiredLink?, state: BridgeSnapshot) {
        val output = state.receiveLatencyRoute.takeIf {
            peer != null && peer === desiredLink && state.plan?.source == null &&
                !state.routePending && !state.playbackOpening &&
                state.stats?.let { !it.playbackFailed && !it.remoteDisconnected } == true
        }
        val previous = receiveDiagnosticRoute
        if (peer == null || output == null) {
            receiveDiagnosticRoute = null
        } else if (previous == null || previous.peer !== peer || previous.output !== output) {
            receiveDiagnosticRoute = ReceiveDiagnosticRoute(peer, output)
        }
    }

    var pending: StartRequest? = null
    var changeRoute: ((RouteChange) -> Unit)? = null
    var audioPreferenceLocalId: String? = null
    var changePlaybackBoost: ((String) -> Unit)? = null
    var mixer: StreamMixer? = null
    var changeAudioPreference: ((String, AudioPreferenceField, Int) -> Boolean)? = null
    var forgetAudioPreferences: ((AudioPreferenceForgetRequest) -> Boolean)? = null
    val audioPreferenceWork = AudioPreferenceWork()
    val audioPreferenceEdits get() = audioPreferenceWork.edits
    var declineRemoteSend: ((AudioRouteRequest) -> Unit)? = null
    @Volatile var mediaLink: RemoteMediaLink? = null
    // Presentation may need to wake before any inventory has granted control ownership.
    private val mediaPresentationWake = AtomicReference<RemoteMediaLink?>()

    fun registerMediaPresentationWake(owner: RemoteMediaLink) {
        mediaPresentationWake.set(owner)
    }

    fun clearMediaPresentationWake(owner: RemoteMediaLink) {
        mediaPresentationWake.compareAndSet(owner, null)
    }

    @Volatile var mediaPresentationGeneration = 0L
        private set
    var onDiscoveryChanged: (() -> Unit)? = null
    var discovery: DiscoveryController? = null
    var incoming: DiscoveryController.Event? = null
    var snapshot = BridgeSnapshot()
        private set
    private val peerErrors = ClientErrors()
    val clientErrors get() = peerErrors.visible

    private val listeners = mutableSetOf<(BridgeSnapshot) -> Unit>()
    @Volatile var hasUiObservers = false
        private set
    var systemMediaChanged: ((BridgeSnapshot) -> Unit)? = null
    @Volatile private var receivingMedia = false
    val observesRemoteMedia: Boolean get() = hasUiObservers || receivingMedia

    fun observeReceivingMedia(receive: Boolean) {
        if (receivingMedia == receive) return
        receivingMedia = receive
        if (!hasUiObservers) {
            mediaPresentationGeneration++
            if (!receive) clearMediaPresentation()
            mediaPresentationWake.get()?.resetPresentation()
        }
    }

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
        val firstUiObserver = !hasUiObservers
        val startingPresentation = !observesRemoteMedia
        listeners.add(listener)
        hasUiObservers = true
        listener(snapshot)
        if (startingPresentation) mediaPresentationWake.get()?.resetPresentation()
        else if (firstUiObserver) mediaPresentationWake.get()?.wakeVisibleRemoteMedia()
        // The service can now be sleeping until a hidden recovery deadline.
        // Restore ordinary foreground cadence without waiting for a peer event.
        if (firstUiObserver && hasUiObservers && desiredLink != null) discovery?.requestForegroundPoll()
    }

    fun remove(listener: (BridgeSnapshot) -> Unit) {
        if (!listeners.remove(listener) || listeners.isNotEmpty()) return
        hasUiObservers = false
        if (receivingMedia) return
        mediaPresentationGeneration++
        clearMediaPresentation()
        mediaPresentationWake.get()?.resetPresentation()
    }

    fun retireMediaOwner() {
        invalidateMediaCommands()
        clearMediaPresentation()
    }

    fun invalidateMediaCommands() {
        mediaLink = null
        mediaPresentationGeneration++
    }

    private fun clearMediaPresentation() {
        if (snapshot.remoteMediaOwner == null && snapshot.remoteMedia == RemoteMediaState.Empty &&
            snapshot.recoveringMedia == null
        ) return
        publish(snapshot.copy(remoteMedia = RemoteMediaState.Empty, remoteMediaOwner = null, recoveringMedia = null))
    }

    fun setClientError(deviceId: String, message: String?) {
        if (message == null) peerErrors.clear(deviceId)
        else peerErrors.update(deviceId, ClientErrorSource.ACTION, message)
    }

    fun setClientError(deviceId: String, source: ClientErrorSource, message: String?) =
        peerErrors.update(deviceId, source, message)

    fun publish(next: BridgeSnapshot) {
        snapshot = next
        systemMediaChanged?.invoke(next)
        listeners.toList().forEach { it(next) }
    }
}

internal enum class DeviceKind(private val wireName: String) {
    Desktop("desktop"),
    Laptop("laptop"),
    Ipad("ipad"),
    Android("android"),
    Ios("ios"),
    Pc("pc"),
    Unknown("unknown");

    companion object {
        fun fromWire(name: String): DeviceKind = entries.firstOrNull { it.wireName == name } ?: Unknown
    }
}

internal data class NearbyDevice(val id: String, val name: String, val kind: DeviceKind = DeviceKind.Unknown)

internal data class IncomingOffer(val id: String, val device: NearbyDevice)

internal data class DiscoveryUi(
    val devices: List<NearbyDevice> = emptyList(),
    val knownDevices: List<NearbyDevice> = emptyList(),
    val selectedDevice: NearbyDevice? = null,
    val incoming: IncomingOffer? = null,
    val outgoingName: String? = null,
    val connectingName: String? = null,
    val reconnectingName: String? = null,
    val discoveryError: String? = null,
    val clientErrors: Map<String, String> = emptyMap(),
)
