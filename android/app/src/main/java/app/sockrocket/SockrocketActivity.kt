package app.sockrocket

import android.Manifest
import android.app.NativeActivity
import android.content.Intent
import android.content.pm.PackageManager
import android.net.VpnService
import android.os.Build
import android.os.Bundle

class SockrocketActivity : NativeActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        VpnBridge.activity = this
        requestNotificationPermission()
        VpnBridge.consumePendingStart()
    }

    override fun onResume() {
        super.onResume()
        VpnBridge.activity = this
        VpnBridge.consumePendingStart()
    }

    override fun onDestroy() {
        if (VpnBridge.activity === this) {
            VpnBridge.activity = null
        }
        super.onDestroy()
    }

    @Deprecated("NativeActivity still delivers VPN consent through this callback")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == VpnBridge.REQUEST_VPN) {
            VpnBridge.onPrepareResult(resultCode == RESULT_OK)
        }
    }

    fun prepareVpn() {
        val intent = VpnService.prepare(this)
        if (intent != null) {
            startActivityForResult(intent, VpnBridge.REQUEST_VPN)
        } else {
            VpnBridge.onPrepareResult(true)
        }
    }

    private fun requestNotificationPermission() {
        if (Build.VERSION.SDK_INT < 33) {
            return
        }
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 72)
        }
    }
}
