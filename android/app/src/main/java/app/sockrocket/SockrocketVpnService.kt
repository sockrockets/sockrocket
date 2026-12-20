package app.sockrocket

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.VpnService
import android.os.Build
import android.os.Handler
import android.os.Looper

class SockrocketVpnService : VpnService() {
    @Volatile
    private var session: Long? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val id = intent?.getLongExtra(SESSION, 0L) ?: 0L
        when {
            intent?.action == DISCONNECT && session == id -> finishSession(VpnBridge.STOPPED)
            intent?.action != START || !VpnBridge.expects(id) -> {
                // A revoked or cancelled request may already be in Android's
                // dispatch queue. Never replace the current TUN with a stale one.
                if (session == null) stopSelf(startId)
            }
            session == id -> Unit
            session != null -> VpnBridge.stopped(id, VpnBridge.START_FAILED)
            else -> startTunnel(id, intent.getIntExtra(MTU, 0))
        }
        return START_NOT_STICKY
    }

    private fun startTunnel(id: Long, mtu: Int) {
        session = id
        instance = this
        try {
            val launch = PendingIntent.getActivity(
                this, 0, Intent(this, SockrocketActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
            )
            showNotification(id, launch)
            val descriptor = Builder()
                .setSession(getString(R.string.app_name))
                .setConfigureIntent(launch)
                .setMtu(mtu)
                .addAddress("10.10.0.2", 24)
                .addRoute("0.0.0.0", 0)
                .addDnsServer("10.10.0.1")
                .addAddress("fd9a:4c2e:17b0::2", 64)
                .addRoute("::", 0)
                .addDnsServer("fd9a:4c2e:17b0::1")
                .addDisallowedApplication(packageName)
                .setBlocking(false)
                .establish()
            if (descriptor == null) {
                finishSession(VpnBridge.REVOKED)
                return
            }
            // detachFd transfers sole ownership, including stale sessions.
            // The Rust recipient closes rejected descriptors immediately.
            val accepted = descriptor.use { VpnBridge.nativeOnTunReady(id, it.detachFd()) }
            if (!accepted) finishSession(VpnBridge.STOPPED)
        } catch (_: Exception) {
            finishSession(VpnBridge.START_FAILED)
        }
    }

    override fun onDestroy() {
        finishSession(VpnBridge.DESTROYED, stop = false)
        super.onDestroy()
    }

    override fun onRevoke() {
        // Android may call this on a Binder thread. Keep the same ordering as
        // start, user disconnect, and service destruction on the main looper.
        val revoked = session ?: return
        Handler(Looper.getMainLooper()).post {
            if (session == revoked) finishSession(VpnBridge.REVOKED)
        }
    }

    // A Rust-initiated stop already has a terminal result. Echoing STOPPED
    // here could mask a driver startup error or unexpected TUN exit.
    private fun finishSession(reason: Int?, stop: Boolean = true) {
        val id = session ?: return
        session = null
        if (instance === this) instance = null
        if (reason != null) VpnBridge.stopped(id, reason)
        stopForeground(STOP_FOREGROUND_REMOVE)
        if (stop) stopSelf()
    }

    private fun showNotification(id: Long, launch: PendingIntent) {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(
                CHANNEL_ID, getString(R.string.vpn_channel), NotificationManager.IMPORTANCE_LOW,
            ),
        )
        val disconnect = PendingIntent.getService(
            this,
            id.toInt(),
            Intent(this, SockrocketVpnService::class.java).setAction(DISCONNECT).putExtra(SESSION, id),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val notification = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(getString(R.string.vpn_running))
            .setSmallIcon(android.R.drawable.ic_lock_lock)
            .setContentIntent(launch)
            .setCategory(Notification.CATEGORY_SERVICE)
            .setOnlyAlertOnce(true)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(null, getString(R.string.vpn_disconnect), disconnect).build())
            .build()
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    companion object {
        const val START = "app.sockrocket.START"
        const val SESSION = "app.sockrocket.SESSION"
        const val MTU = "app.sockrocket.MTU"
        private const val DISCONNECT = "app.sockrocket.DISCONNECT"
        private const val CHANNEL_ID = "sockrocket-vpn"
        private const val NOTIFICATION_ID = 17

        @Volatile
        private var instance: SockrocketVpnService? = null

        fun stopSession(id: Long) {
            instance?.takeIf { it.session == id }?.finishSession(null)
        }

        fun protectFd(fd: Int): Boolean = instance?.protect(fd) ?: false
    }
}
