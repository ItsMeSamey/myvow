package app.smallthings.airbridge

internal object NativeDiscovery {
    init {
        System.loadLibrary("airbridge_android")
    }

    @JvmStatic external fun start(name: String, port: Int, preferHost: Boolean): Long
    @JvmStatic external fun setPort(handle: Long, port: Int)

    /** Packed [id, name] pairs. */
    @JvmStatic external fun devices(handle: Long): Array<String>

    @JvmStatic external fun offer(handle: Long, deviceId: String): String
    @JvmStatic external fun accept(handle: Long, offerId: String)
    @JvmStatic external fun decline(handle: Long, offerId: String)
    @JvmStatic external fun cancel(handle: Long, offerId: String)

    /**
     * Packed [kind, offerId, deviceId, deviceName, bind, remote, key, detail] records.
     * Unused fields are empty. A connected record with an empty remote starts an audio host.
     * The connected address and key fields are for audio startup and must stay out of UI and logs.
     */
    @JvmStatic external fun poll(handle: Long): Array<String>

    @JvmStatic external fun stop(handle: Long)
}
