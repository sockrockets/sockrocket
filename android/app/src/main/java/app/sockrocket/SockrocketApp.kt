package app.sockrocket

import android.app.Application

class SockrocketApp : Application() {
    override fun onCreate() {
        super.onCreate()
        VpnBridge.appContext = applicationContext
    }
}
