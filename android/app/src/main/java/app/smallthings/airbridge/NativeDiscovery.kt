package app.smallthings.airbridge

internal object NativeDiscovery {
    init {
        System.loadLibrary("airbridge_android")
    }

    @JvmStatic external fun start(name: String, port: Int, preferHost: Boolean, pairingDirectory: String): Long
    /** Synchronously duplicates a writer retained by its ParcelFileDescriptor owner. */
    @JvmStatic external fun setChangeSocket(handle: Long, writer: Int)
    @JvmStatic external fun checkListening(handle: Long)
    @JvmStatic external fun refresh(handle: Long)
    /** Persistent public device identity; never contains pairing key material. */
    @JvmStatic external fun localId(handle: Long): String

    /** Packed [id, name, deviceKind] records. */
    @JvmStatic external fun devices(handle: Long): Array<String>
    @JvmStatic external fun knownDevices(handle: Long): Array<String>

    @JvmStatic external fun offer(handle: Long, deviceId: String): String
    @JvmStatic external fun reconnect(handle: Long, deviceId: String): String
    @JvmStatic external fun isRemembered(handle: Long, deviceId: String): Boolean
    @JvmStatic external fun forgetDevice(handle: Long, deviceId: String)
    @JvmStatic external fun accept(handle: Long, offerId: String)
    @JvmStatic external fun decline(handle: Long, offerId: String)
    @JvmStatic external fun busy(handle: Long, offerId: String)
    @JvmStatic external fun cancel(handle: Long, offerId: String)

    /**
     * Packed [kind, offerId, deviceId, deviceName, deviceKind, intent flags, reservation, detail].
     * The first two flag bits identify an authenticated remembered or recovering request.
     * A connected record carries a native audio reservation for foreground service startup.
     */
    @JvmStatic external fun poll(handle: Long): Array<String>

    @JvmStatic external fun stop(handle: Long)
}
