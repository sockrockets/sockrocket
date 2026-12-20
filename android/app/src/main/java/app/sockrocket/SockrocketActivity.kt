package app.sockrocket

import android.Manifest
import android.app.AlertDialog
import android.app.NativeActivity
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.os.Build
import android.text.InputFilter
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.WindowInsetsController
import android.view.WindowManager
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import android.widget.FrameLayout

class SockrocketActivity : NativeActivity() {
    private var editor: AlertDialog? = null

    override fun onResume() {
        super.onResume()
        updateNavigationIcons(resources.configuration)
        VpnBridge.resume(this)
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        updateNavigationIcons(newConfig)
    }

    private fun isLight(config: Configuration) =
        (config.uiMode and Configuration.UI_MODE_NIGHT_MASK) != Configuration.UI_MODE_NIGHT_YES

    // GPUI sets the navigation bar background. Keep the system buttons
    // readable when the phone uses three-button navigation.
    @Suppress("DEPRECATION")
    private fun updateNavigationIcons(config: Configuration) {
        if (Build.VERSION.SDK_INT >= 30) {
            val mask = WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS
            window.insetsController?.setSystemBarsAppearance(if (isLight(config)) mask else 0, mask)
        } else {
            val view = window.decorView
            val flag = View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR
            view.systemUiVisibility = if (isLight(config)) {
                view.systemUiVisibility or flag
            } else {
                view.systemUiVisibility and flag.inv()
            }
        }
    }

    override fun onPause() {
        VpnBridge.pause(this)
        super.onPause()
    }

    override fun onDestroy() {
        VpnBridge.pause(this)
        editor?.dismiss()
        if (isFinishing) VpnBridge.cancelPicker()
        super.onDestroy()
    }

    @Deprecated("NativeActivity delivers VPN consent and document results through this callback")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        VpnBridge.activityResult(applicationContext, requestCode, resultCode == RESULT_OK, data)
    }

    /** A null query opens the multiline importer. Search keeps the previous query on cancel. */
    fun editText(query: String?) {
        check(editor == null)
        val search = query != null
        val theme = if (isLight(resources.configuration)) {
            android.R.style.Theme_Material_Light_Dialog_Alert
        } else {
            android.R.style.Theme_Material_Dialog_Alert
        }
        val builder = AlertDialog.Builder(this, theme)
        val input = EditText(builder.context).apply {
            isSingleLine = search
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
                (if (search) 0 else InputType.TYPE_TEXT_FLAG_MULTI_LINE)
            imeOptions = EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or
                (if (search) EditorInfo.IME_ACTION_SEARCH else EditorInfo.IME_ACTION_NONE)
            importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
            isSaveEnabled = false
            if (search) {
                filters = arrayOf(InputFilter.LengthFilter(128))
                setHint(R.string.search_hint)
                setText(query)
                selectAll()
            } else {
                setHint(R.string.import_hint)
                gravity = Gravity.START or Gravity.TOP
                minLines = 4
                maxLines = 9
            }
        }
        val content = FrameLayout(this).apply {
            val pad = (resources.displayMetrics.density * 20).toInt()
            setPadding(pad, pad / 2, pad, 0)
            addView(input)
        }
        var submitted = false
        builder.setTitle(if (search) R.string.search_title else R.string.import_title)
            .setView(content)
            .setPositiveButton(if (search) R.string.search_action else R.string.import_action) { _, _ ->
                submitted = true
                val value = input.text.toString()
                if (search) VpnBridge.nativeOnSearch(value) else VpnBridge.importText(value)
            }
            .setNegativeButton(android.R.string.cancel, null)
            .setOnDismissListener {
                editor = null
                if (!search && !submitted) VpnBridge.importText(null)
            }
        if (search) {
            builder.setNeutralButton(R.string.search_clear) { _, _ -> VpnBridge.nativeOnSearch("") }
        }
        val dialog = builder.create()
        if (!search) dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        dialog.window?.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE)
        input.setOnEditorActionListener { _, action, _ ->
            if (search && action == EditorInfo.IME_ACTION_SEARCH) {
                dialog.getButton(AlertDialog.BUTTON_POSITIVE).performClick()
                true
            } else false
        }
        dialog.show()
        editor = dialog
        input.requestFocus()
    }

    // Notification visibility is optional. Ask only after the first VPN
    // approval, and never hold connection startup on this separate permission.
    fun offerNotifications() {
        if (Build.VERSION.SDK_INT < 33 ||
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED
        ) {
            return
        }
        val preferences = getPreferences(MODE_PRIVATE)
        if (!preferences.getBoolean("notification_offered", false)) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 72)
            preferences.edit().putBoolean("notification_offered", true).apply()
        }
    }
}
