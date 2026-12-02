package app.smallthings.airbridge

import java.io.IOException

/** Main-thread ownership of the saved identity. Capture authorization belongs to the live service. */
internal class ConnectionSelection(private val store: ConnectionSelectionStore, private val now: () -> Long) {
    private var restored = false
    private var recordedOwner: DesiredLink? = null
    private var nextRestore = 0L
    private var nextSave = 0L
    private var nextStop = 0L
    private val pendingStops = mutableMapOf<String, Boolean>()
    var restoreWarning: String? = null
        private set

    fun select(link: DesiredLink, captureReviewSource: AudioSource?) {
        val previous = recordedOwner
        if (previous != null && previous.device.id != link.device.id) retire(previous.device.id)
        restored = true
        recordedOwner = null
        nextSave = 0L
        BridgeRuntime.desiredLink = link
        if (captureReviewSource != null) requireCaptureReview(link, captureReviewSource)
    }

    fun serviceEnded() {
        restored = false
        nextRestore = 0L
    }

    /** Resolve the active peer before dispatching any incoming recovery or originating one. */
    fun restore(controller: DiscoveryController, audio: PeerAudioPreferences): Boolean {
        if (!retryStops()) return false
        if (restored || BridgeRuntime.desiredLink != null) return true
        if (now() < nextRestore) return false
        try {
            val saved = store.read()
            val id = saved.peerId
            if (id != null) {
                val peer = controller.knownDevices().firstOrNull { it.id == id }
                if (peer == null) {
                    if (store.stop(saved.generation) == null) return false
                } else {
                    val settings = audio.read(id)
                    val link = DesiredLink(peer, SessionPlan(null, settings.receive, peer.name), saved.initiated, true)
                    BridgeRuntime.desiredLink = link
                    recordedOwner = link
                    if (settings.send) requireCaptureReview(link, settings.source)
                }
            }
            restored = true
            return true
        } catch (_: InvalidConnectionSelection) {
            restored = true
            restoreWarning = "Could not read the saved connection. Choose a device to connect again."
            return true
        } catch (failure: Throwable) {
            if (failure !is IOException && failure !is RuntimeException && failure !is LinkageError) throw failure
            nextRestore = now() + STORAGE_RETRY_MS
        }
        return false
    }

    fun rememberAuthenticated(link: DesiredLink, controller: DiscoveryController) {
        if (!link.agreed || link.restartRetired || BridgeRuntime.desiredLink !== link || recordedOwner === link ||
            now() < nextSave || !retryStops()
        ) return
        nextSave = now() + STORAGE_RETRY_MS
        try {
            if (!controller.isRemembered(link.device)) return
            val saved = readForExplicitChoice()
            if (store.select(saved.generation, link.device.id, link.initiated) == null) return
            recordedOwner = link
            restoreWarning = null
            BridgeRuntime.setClientError(link.device.id, ClientErrorSource.SELECTION, null)
        } catch (failure: Throwable) {
            if (failure !is IOException && failure !is RuntimeException && failure !is LinkageError) throw failure
            BridgeRuntime.setClientError(link.device.id, ClientErrorSource.SELECTION,
                "Could not save this connection for restart. VOW will retry.")
        }
    }

    /** Attempt the stop synchronously, before teardown or pairing removal. */
    fun retire(peerId: String): Boolean {
        val link = BridgeRuntime.desiredLink?.takeIf { it.device.id == peerId }
        if (link != null) {
            link.restartRetired = true
            BridgeRuntime.retireMediaOwner()
            captureReviewed(link)
        }
        pendingStops[peerId] = link != null || pendingStops[peerId] == true
        nextStop = 0L
        return retryStops()
    }

    fun retryStops(): Boolean {
        if (pendingStops.isEmpty()) return true
        if (now() < nextStop) return false
        nextStop = now() + STORAGE_RETRY_MS
        val pending = pendingStops.iterator()
        while (pending.hasNext()) {
            val (id, wasSelected) = pending.next()
            try {
                val record = if (wasSelected) readForExplicitChoice() else store.read()
                if ((record.peerId == id || record.generation == 0L) && store.stop(record.generation) == null) {
                    return false
                }
                if (recordedOwner?.device?.id == id) recordedOwner = null
                BridgeRuntime.setClientError(id, ClientErrorSource.SELECTION, null)
                pending.remove()
            } catch (_: InvalidConnectionSelection) {
                // Forget can revoke an unrelated pairing without replacing an unidentified record.
                if (wasSelected) return failedStop(id)
                pending.remove()
            } catch (_: IOException) {
                return failedStop(id)
            } catch (_: RuntimeException) {
                return failedStop(id)
            }
        }
        return true
    }

    private fun readForExplicitChoice(): StoredConnectionSelection = try {
        store.read()
    } catch (_: InvalidConnectionSelection) {
        store.resetInvalid() ?: store.read()
    }

    private fun failedStop(id: String): Boolean {
        BridgeRuntime.setClientError(id, ClientErrorSource.SELECTION,
            "Could not save the disconnect for restart. VOW will retry.")
        return false
    }

    fun captureEnded(link: DesiredLink) {
        val source = link.plan.source ?: return
        if (BridgeRuntime.desiredLink !== link || link.restartRetired) return
        link.plan = link.plan.copy(source = null)
        requireCaptureReview(link, source)
    }

    private fun requireCaptureReview(link: DesiredLink, source: AudioSource) {
        link.restoredCapturePending = true
        val message = if (source == AudioSource.PLAYBACK) {
            "Turn Send local audio on to review playback sharing."
        } else {
            "Turn Send local audio on to review microphone access."
        }
        BridgeRuntime.setClientError(link.device.id, ClientErrorSource.CAPTURE_REVIEW, message)
    }

    fun captureReviewed(link: DesiredLink) {
        if (BridgeRuntime.desiredLink !== link || !link.restoredCapturePending) return
        link.restoredCapturePending = false
        BridgeRuntime.setClientError(link.device.id, ClientErrorSource.CAPTURE_REVIEW, null)
    }

    private companion object {
        const val STORAGE_RETRY_MS = 2_000L
    }
}
