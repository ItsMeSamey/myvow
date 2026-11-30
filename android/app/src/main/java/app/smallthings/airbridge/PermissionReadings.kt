package app.smallthings.airbridge

/** Presentation-only observations of Android settings, retained when the Activity is recreated. */
internal class PermissionReadings {
    private class Reading<T : Any> {
        var value: T? = null
        private var verifiedAt = 0L

        fun refresh(nowMs: Long, read: () -> T?) {
            val current = try {
                read()
            } catch (_: RuntimeException) {
                null
            }
            if (current != null) {
                value = current
                verifiedAt = nowMs
            } else if (nowMs - verifiedAt !in 0L until MAX_STALE_MS) {
                value = null
            }
        }
    }

    private val notifications = Reading<Boolean>()
    private val media = Reading<Boolean>()
    private val background = Reading<BackgroundUse>()

    val notificationsAllowed: Boolean? get() = notifications.value
    val mediaAccessAllowed: Boolean? get() = media.value
    val backgroundUse: BackgroundUse get() = background.value ?: BackgroundUse.UNKNOWN

    fun refresh(nowMs: Long, notifications: () -> Boolean?, mediaAccess: () -> Boolean?, background: () -> BackgroundUse?) {
        this.notifications.refresh(nowMs, notifications)
        media.refresh(nowMs, mediaAccess)
        this.background.refresh(nowMs, background)
    }

    fun reviewingNotifications() { notifications.value = null }
    fun reviewingMediaAccess() { media.value = null }
    fun reviewingBackground() { background.value = null }

    private companion object {
        const val MAX_STALE_MS = 30_000L
    }
}
