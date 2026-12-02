package dev.murmur.screen

import androidx.activity.ComponentActivity
import android.content.Intent
import android.media.projection.MediaProjectionManager
import android.os.Bundle
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat

/**
 * Transparent consent trampoline: Android only lets a foreground
 * activity ask for MediaProjection, so the dashboard card lands here,
 * we forward the result to the service, and get out of the way.
 */
class ScreenMirrorActivity : ComponentActivity() {
    private val consent =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
            if (result.resultCode == RESULT_OK && result.data != null) {
                val svc = Intent(this, ScreenMirrorService::class.java)
                    .putExtra(EXTRA_RESULT_CODE, result.resultCode)
                    .putExtra(EXTRA_DATA, result.data)
                ContextCompat.startForegroundService(this, svc)
            }
            finish()
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val mgr = getSystemService(MediaProjectionManager::class.java)
        consent.launch(mgr.createScreenCaptureIntent())
    }

    companion object {
        const val EXTRA_RESULT_CODE = "dev.murmur.screen.RESULT_CODE"
        const val EXTRA_DATA = "dev.murmur.screen.DATA"
    }
}
