package app.smallthings.airbridge

internal object NativeDiscovery {
    init {
        System.loadLibrary("airbridge_android")
    }

    @JvmStatic external fun start(name: String, port: Int, preferHost: Boolean): Long

    /** Packed [id, name] pairs. */
    @JvmStatic external fun devices(handle: Long): Array<String>

    @JvmStatic external fun offer(handle: Long, deviceId: String): String
    @JvmStatic external fun accept(handle: Long, offerId: String)
    @JvmStatic external fun decline(handle: Long, offerId: String)
    @JvmStatic external fun cancel(handle: Long, offerId: String)

    /**
     * Packed [kind, offerId, deviceId, deviceName, reserved, reserved, reservation, detail] records.
     * A connected record carries a native audio reservation for foreground service startup.
     */
    @JvmStatic external fun poll(handle: Long): Array<String>

    @JvmStatic external fun stop(handle: Long)
}
