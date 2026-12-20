package app.sockrocket

import android.app.Application

class SockrocketApp : Application() {
    override fun onCreate() {
        super.onCreate()
        System.loadLibrary("sockrocket_android")
        // Register the app class with the native workers before an Activity or
        // service is created. A running tunnel can outlive the Activity.
        VpnBridge.nativeRegister()
    }
}
