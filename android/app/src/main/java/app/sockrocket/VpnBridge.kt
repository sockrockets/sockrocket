package app.sockrocket

import android.content.ClipboardManager
import android.content.ContentResolver
import android.content.Context
import android.content.Intent
import android.net.VpnService
import android.os.Handler
import android.os.Looper
import java.io.ByteArrayOutputStream
import java.lang.ref.WeakReference

/** All mutable request state belongs to the main looper. */
object VpnBridge {
    const val STOPPED = 0
    const val DENIED = 1
    const val REVOKED = 2
    const val START_FAILED = 3
    const val DESTROYED = 4

    private const val LIMIT = 8 * 1024 * 1024
    private const val FILE_CANCELLED = 1
    private const val FILE_TOO_LARGE = 2
    private const val FILE_UNREADABLE = 3

    private data class Start(val session: Long, val mtu: Int, val code: Int)

    private val main = Handler(Looper.getMainLooper())
    @Volatile
    private var resumed = WeakReference<SockrocketActivity>(null)
    private var nextCode = 100
    private var pending: Start? = null
    private var prompt: Int? = null
    private var requested: Long? = null
    private var picker: Int? = null

    // A result from a cancelled permission prompt must never approve a later
    // connection, including after the Activity has been recreated.
    private fun requestCode(): Int {
        if (nextCode > 65534) nextCode = 100
        return nextCode++
    }

    fun resume(activity: SockrocketActivity) {
        resumed = WeakReference(activity)
        prepare()
    }

    fun pause(activity: SockrocketActivity) {
        if (resumed.get() === activity) resumed.clear()
    }

    @JvmStatic
    fun requestStart(session: Long, mtu: Int): Boolean = main.post {
        if (requested == session) return@post
        if (requested != null) {
            nativeOnTunStopped(session, START_FAILED)
            return@post
        }
        requested = session
        pending = Start(session, mtu, requestCode())
        prepare()
    }

    @JvmStatic
    fun requestStop(session: Long) {
        main.post {
            if (requested == session) clearRequest()
            SockrocketVpnService.stopSession(session)
        }
    }

    fun expects(session: Long): Boolean = requested == session && pending == null

    private fun clearRequest() {
        requested = null
        pending = null
        prompt = null
    }

    fun stopped(session: Long, reason: Int) {
        if (requested == session) clearRequest()
        nativeOnTunStopped(session, reason)
    }

    private fun prepare() {
        val start = pending ?: return
        val activity = resumed.get() ?: return
        if (prompt != null) return
        try {
            val intent = VpnService.prepare(activity)
            if (intent != null) {
                prompt = start.code
                activity.startActivityForResult(intent, start.code)
                return
            }
            pending = null
            val service = Intent(activity, SockrocketVpnService::class.java)
                .setAction(SockrocketVpnService.START)
                .putExtra(SockrocketVpnService.SESSION, start.session)
                .putExtra(SockrocketVpnService.MTU, start.mtu)
            checkNotNull(activity.startForegroundService(service))
        } catch (_: Exception) {
            stopped(start.session, START_FAILED)
            return
        }
        runCatching { activity.offerNotifications() }
    }

    fun activityResult(context: Context, code: Int, granted: Boolean, data: Intent?) {
        if (code == picker) {
            picker = null
            if (granted) readDocument(context.contentResolver, data)
            else nativeOnFile(null, FILE_CANCELLED)
            return
        }
        val start = pending ?: return
        if (prompt != code || start.code != code) return
        prompt = null
        if (!granted) {
            stopped(start.session, DENIED)
        } else {
            // onActivityResult normally precedes onResume. Recheck permission
            // on the foreground Activity, never start a service in background.
            prepare()
        }
    }

    private fun boundedUtf8(text: CharSequence): ByteArray? {
        if (text.length > LIMIT) return null
        return text.toString().toByteArray(Charsets.UTF_8).takeIf { it.size <= LIMIT }
    }

    // Only invoked by an explicit paste action. Never coerce URIs to text,
    // as that could read private data from a third-party content provider.
    @JvmStatic
    fun readClipboard(): ByteArray? {
        val activity = resumed.get() ?: return byteArrayOf()
        val clipboard = activity.getSystemService(ClipboardManager::class.java)
        val clip = clipboard.primaryClip ?: return byteArrayOf()
        if (clip.itemCount == 0) return byteArrayOf()
        val text = clip.getItemAt(0).text ?: return byteArrayOf()
        return boundedUtf8(text)
    }

    @JvmStatic
    fun requestImportText(): Boolean = main.post {
        try {
            checkNotNull(resumed.get()).editText(null)
        } catch (_: Exception) {
            nativeOnFile(null, FILE_UNREADABLE)
        }
    }

    fun importText(value: String?) {
        if (value == null) {
            nativeOnFile(null, FILE_CANCELLED)
            return
        }
        Thread({
            val data = boundedUtf8(value)
            nativeOnFile(data, if (data == null) FILE_TOO_LARGE else 0)
        }, "sockrocket-text").start()
    }

    @JvmStatic
    fun requestSearch(initial: String): Boolean {
        if (resumed.get() == null) return false
        return main.post { runCatching { resumed.get()?.editText(initial) } }
    }

    @JvmStatic
    fun requestImportFile(): Boolean = main.post {
        val activity = resumed.get()
        if (activity == null || picker != null) {
            nativeOnFile(null, FILE_UNREADABLE)
            return@post
        }
        val code = requestCode()
        picker = code
        try {
            val intent = Intent(Intent.ACTION_OPEN_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType("*/*")
            activity.startActivityForResult(intent, code)
        } catch (_: Exception) {
            picker = null
            nativeOnFile(null, FILE_UNREADABLE)
        }
    }

    fun cancelPicker() {
        if (picker == null) return
        picker = null
        nativeOnFile(null, FILE_CANCELLED)
    }

    private fun readDocument(resolver: ContentResolver, data: Intent?) {
        val uri = data?.data
        if (uri == null || uri.scheme != ContentResolver.SCHEME_CONTENT) {
            nativeOnFile(null, FILE_UNREADABLE)
            return
        }
        // Do not persist a URI grant, send a private filename through JNI or
        // trust a provider's claimed size. Rust validates UTF-8 before parsing.
        Thread({
            try {
                val output = ByteArrayOutputStream()
                val buffer = ByteArray(32 * 1024)
                checkNotNull(resolver.openInputStream(uri)).use { input ->
                    while (true) {
                        val count = input.read(buffer)
                        if (count < 0) break
                        if (count == 0) throw java.io.IOException()
                        if (count > LIMIT - output.size()) {
                            nativeOnFile(null, FILE_TOO_LARGE)
                            return@Thread
                        }
                        output.write(buffer, 0, count)
                    }
                }
                nativeOnFile(output.toByteArray(), 0)
            } catch (_: Exception) {
                nativeOnFile(null, FILE_UNREADABLE)
            }
        }, "sockrocket-file").start()
    }

    @JvmStatic
    fun protectFd(fd: Int): Boolean = SockrocketVpnService.protectFd(fd)

    @JvmStatic
    external fun nativeRegister()

    @JvmStatic
    external fun nativeOnSearch(query: String)

    @JvmStatic
    external fun nativeOnTunReady(session: Long, fd: Int): Boolean

    @JvmStatic
    private external fun nativeOnTunStopped(session: Long, reason: Int)

    @JvmStatic
    private external fun nativeOnFile(data: ByteArray?, failure: Int)
}
