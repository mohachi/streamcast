package app.streamcast

/**
 * JNI bridge over the Rust `streamcast-core` (see
 * src/android_jni.rs + src/core_api.rs). All `native*` calls are
 * quick except [nextUnit], which blocks up to its timeout —
 * call it from a worker thread only.
 */
class Core private constructor(private var ptr: Long) {

    companion object {
        init {
            System.loadLibrary("streamcast")
        }

        fun create(audioEnabled: Boolean): Core {
            val c = Core(0)
            c.ptr = c.nativeCreate(audioEnabled)
            return c
        }
    }

    fun close() {
        if (ptr != 0L) {
            nativeDestroy(ptr)
            ptr = 0L
        }
    }

    fun isOpen(): Boolean = ptr != 0L

    fun lanIp(): String = nativeLanIp(ptr)
    fun instanceId(): String = nativeInstanceId(ptr)
    fun advertisedName(): String = nativeAdvertisedName(ptr)

    /** Fresh multicast destination as "group:port". */
    fun allocMulticast(): String = nativeAllocMulticast(ptr)

    fun startPublish(group: String, port: Int, iface: String): Boolean =
        nativeStartPublish(ptr, group, port, iface)

    /** Sender started already? It runs once per process; reuse the
     *  destination instead of starting it again. */
    fun multicastActive(): Boolean = nativeMulticastActive(ptr)

    fun feedAu(data: ByteArray, tsMs: Long) = nativeFeedAu(ptr, data, tsMs)
    fun feedOpus(data: ByteArray, tsMs: Long) = nativeFeedOpus(ptr, data, tsMs)

    fun advertise(name: String, group: String, port: Int, webrtcUrl: String, lanIp: String): Boolean =
        nativeAdvertise(ptr, name, group, port, webrtcUrl, lanIp)

    fun stopAdvertise() = nativeStopAdvertise(ptr)

    fun startDiscovery(): Boolean = nativeStartDiscovery(ptr)
    fun pollDiscoveryJson(): String = nativePollDiscovery(ptr)

    fun startReceive(group: String, port: Int, iface: String): Boolean =
        nativeStartReceive(ptr, group, port, iface)

    fun stopReceive() = nativeStopReceive(ptr)

    /**
     * Pull the next received unit (blocking). Returns -1 on
     * timeout, else (type shl 32) | rtpTimestamp with
     * type 1 = video AU, 2 = Opus frame. Follow with
     * [takeUnitBytes].
     */
    fun nextUnit(timeoutMs: Long): Long = nativeNextUnit(ptr, timeoutMs)

    fun takeUnitBytes(): ByteArray = nativeTakeUnitBytes(ptr)

    fun statsJson(): String = nativeStats(ptr)

    // -- JNI (names must match src/android_jni.rs) --
    private external fun nativeCreate(audioEnabled: Boolean): Long
    private external fun nativeDestroy(ptr: Long)
    private external fun nativeLanIp(ptr: Long): String
    private external fun nativeInstanceId(ptr: Long): String
    private external fun nativeAdvertisedName(ptr: Long): String
    private external fun nativeAllocMulticast(ptr: Long): String
    private external fun nativeStartPublish(ptr: Long, group: String, port: Int, iface: String): Boolean
    private external fun nativeMulticastActive(ptr: Long): Boolean
    private external fun nativeFeedAu(ptr: Long, data: ByteArray, tsMs: Long)
    private external fun nativeFeedOpus(ptr: Long, data: ByteArray, tsMs: Long)
    private external fun nativeAdvertise(
        ptr: Long, name: String, group: String, port: Int, webrtcUrl: String, lanIp: String
    ): Boolean

    private external fun nativeStopAdvertise(ptr: Long)
    private external fun nativeStartDiscovery(ptr: Long): Boolean
    private external fun nativePollDiscovery(ptr: Long): String
    private external fun nativeStartReceive(ptr: Long, group: String, port: Int, iface: String): Boolean
    private external fun nativeStopReceive(ptr: Long)
    private external fun nativeNextUnit(ptr: Long, timeoutMs: Long): Long
    private external fun nativeTakeUnitBytes(ptr: Long): ByteArray
    private external fun nativeStats(ptr: Long): String
}
