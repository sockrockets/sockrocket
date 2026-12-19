package app.sockrocket

import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Handler
import android.os.Looper

object VpnBridge {
    const val REQUEST_VPN = 71

    @Volatile
    var appContext: Context? = null

    @Volatile
    var activity: SockrocketActivity? = null

    @Volatile
    private var pendingStart = false

    private val main = Handler(Looper.getMainLooper())

    @JvmStatic
    fun requestStart() {
        pendingStart = true
        main.post { consumePendingStart() }
    }

    @JvmStatic
    fun requestStop() {
        pendingStart = false
        val context = appContext ?: return
        context.stopService(Intent(context, SockrocketVpnService::class.java))
    }

    fun consumePendingStart() {
        if (!pendingStart) {
            return
        }
        val current = activity ?: return
        pendingStart = false
        current.prepareVpn()
    }

    fun onPrepareResult(granted: Boolean) {
        val context = appContext ?: return
        if (!granted) {
            SockrocketVpnService.nativeOnTunStopped()
            return
        }
        val intent = Intent(context, SockrocketVpnService::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            context.startForegroundService(intent)
        } else {
            context.startService(intent)
        }
    }
}
