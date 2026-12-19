package app.sockrocket

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor

class SockrocketVpnService : VpnService() {
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        instance = this
        startInForeground()
        nativeOnVpnReady()
        establishTunnel()
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        teardown()
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }

    override fun onRevoke() {
        teardown()
        stopSelf()
        super.onRevoke()
    }

    private fun startInForeground() {
        val manager = getSystemService(NotificationManager::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            manager.createNotificationChannel(
                NotificationChannel(
                    CHANNEL_ID,
                    getString(R.string.vpn_channel),
                    NotificationManager.IMPORTANCE_LOW,
                ),
            )
        }
        val launch = PendingIntent.getActivity(
            this,
            0,
            Intent(this, SockrocketActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(getString(R.string.vpn_running))
            .setSmallIcon(android.R.drawable.ic_lock_lock)
            .setContentIntent(launch)
            .setOngoing(true)
            .build()
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(
                NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE,
            )
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun establishTunnel() {
        if (handedOff) {
            return
        }
        teardownFd()
        val builder = Builder()
            .setSession("Sockrocket")
            .setMtu(1400)
            .addAddress("10.10.0.2", 24)
            .addRoute("0.0.0.0", 0)
            .addDnsServer("10.10.0.1")
            .addAddress("fd9a:4c2e:17b0::2", 64)
            .addRoute("::", 0)
            .addDnsServer("fd9a:4c2e:17b0::1")
            .setBlocking(false)
        try {
            builder.addDisallowedApplication(packageName)
        } catch (_: Exception) {
            nativeOnTunStopped()
            stopSelf()
            return
        }
        val established = builder.establish()
        if (established == null) {
            nativeOnTunStopped()
            stopSelf()
            return
        }
        tunnel = established
        handedOff = true
        nativeOnTunReady(established.detachFd())
    }

    private fun teardown() {
        handedOff = false
        teardownFd()
        nativeOnTunStopped()
        stopForeground(STOP_FOREGROUND_REMOVE)
    }

    private fun teardownFd() {
        tunnel?.close()
        tunnel = null
    }

    companion object {
        private const val CHANNEL_ID = "sockrocket-vpn"
        private const val NOTIFICATION_ID = 17

        @Volatile
        private var instance: SockrocketVpnService? = null

        @Volatile
        private var tunnel: ParcelFileDescriptor? = null

        @Volatile
        private var handedOff = false

        init {
            System.loadLibrary("sockrocket_android")
        }

        @JvmStatic
        fun protectFd(fd: Int): Boolean {
            val service = instance ?: return false
            return service.protect(fd)
        }

        @JvmStatic
        external fun nativeOnVpnReady()

        @JvmStatic
        external fun nativeOnTunReady(fd: Int)

        @JvmStatic
        external fun nativeOnTunStopped()
    }
}
