package be.mygod.vpnhotspot.util

import android.annotation.SuppressLint
import android.app.ForegroundServiceStartNotAllowedException
import android.app.PendingIntent
import android.content.Intent
import android.graphics.PixelFormat
import android.os.Build
import android.os.DeadObjectException
import android.os.IBinder
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import android.view.View
import android.view.WindowManager
import androidx.core.view.doOnPreDraw
import timber.log.Timber
import java.lang.ref.WeakReference

abstract class KillableTileService : TileService() {
    protected var tapPending = false

    /** Run a tap that arrived before the service binder was ready; call this once the binder connects. */
    protected fun resolveTapPending() {
        if (tapPending) {
            tapPending = false
            onClick()
        }
    }

    override fun onBind(intent: Intent?) = try {
        super.onBind(intent)
    } catch (e: RuntimeException) {
        if (e.cause !is DeadObjectException) throw e
        null
    }

    /**
     * [Tile.updateTile] catches only [android.os.RemoteException]:
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/java/android/service/quicksettings/Tile.java#198
     * Before API 31, SystemUI's `TileServices.updateQsTile` calls `TileServiceManager.setLastUpdate` before applying
     * the new state. That recalculates the bind allowance, and `setBindAllowed(false)` unbinds every tile service over
     * the limit through `TileLifecycleManager.setBindService(false)`, which calls `Context.unbindService` unguarded:
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServices.java#179
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServiceManager.java#152
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServices.java#119
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServiceManager.java#167
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServiceManager.java#197
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileLifecycleManager.java#173
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileLifecycleManager.java#202
     * If that binding is no longer registered, `LoadedApk` throws `IllegalArgumentException("Service not registered")`,
     * which Binder parcels back to this caller:
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/java/android/app/LoadedApk.java#1751
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/java/android/os/Binder.java#1039
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/java/android/os/Parcel.java#1879
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/java/android/os/Parcel.java#2074
     * SystemUI catches it since API 31:
     * https://android.googlesource.com/platform/frameworks/base/+/android-12.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileLifecycleManager.java#209
     * SystemUI throws before it applies the new state, and one retry gets through.
     * `setBindAllowed` records the new allowance and `unbindService` clears `mBound` before the throwing call, so the
     * retried recalculation returns early for that tile instead of unbinding it again.
     * Besides applying the state, the retry only overwrites the first attempt's update time and finishes the
     * recalculation that the throw cut short, since these tiles are not active tiles:
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServices.java#191
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServiceManager.java#154
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServiceManager.java#168
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServiceManager.java#202
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServiceManager.java#173
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/packages/SystemUI/src/com/android/systemui/qs/external/TileServiceManager.java#207
     * If the retry fails too, another tile service over the limit also had a stale binding.
     * That state is lost, but every tile repaints on its next state change and on [onStartListening].
     * Below API 31, this is that known AOSP bug, so it is absorbed silently.
     * From API 31 it is unexpected, such as from a SystemUI that lacks that fix, so it is reported instead of crashing,
     * with any retry failure attached.
     */
    protected fun Tile.updateTileCompat() {
        try {
            updateTile()
        } catch (e: IllegalArgumentException) {
            try {
                updateTile()
            } catch (retry: IllegalArgumentException) {
                e.addSuppressed(retry)
            }
            if (Build.VERSION.SDK_INT >= 31) Timber.w(e)
        }
    }

    protected fun runActivity(intent: Intent) {
        if (Build.VERSION.SDK_INT < 34) @Suppress("DEPRECATION") @SuppressLint("StartActivityAndCollapseDeprecated") {
            startActivityAndCollapse(intent)
        } else startActivityAndCollapse(PendingIntent.getActivity(this, 0, intent, PendingIntent.FLAG_IMMUTABLE))
    }
    fun dismiss() = unlockAndRun {
        runActivity(Intent(this, SelfDismissActivity::class.java).setFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    }
    @Suppress("LeakingThis")
    protected val dismissHandle = WeakReference(this)
    override fun onDestroy() {
        dismissHandle.clear()
        super.onDestroy()
    }

    // Workaround on U: https://github.com/zhanghai/MaterialFiles/commit/7a2b228dfef8e5080d4cc887208b1ac5458c160e
    protected fun startForegroundServiceCompat(service: Intent) {
        try {
            startForegroundService(service)
        } catch (e: ForegroundServiceStartNotAllowedException) {
            if (Build.VERSION.SDK_INT != 34) throw e
            val windowManager = getSystemService(WindowManager::class.java)
            val view = View(this)
            windowManager.addView(view, WindowManager.LayoutParams().apply {
                type = WindowManager.LayoutParams.FIRST_SYSTEM_WINDOW + 35
                format = PixelFormat.TRANSLUCENT
                token = UnblockCentral.TileService_mToken.get(this@KillableTileService) as IBinder?
            })
            view.doOnPreDraw {
                view.post {
                    view.invalidate()
                    view.doOnPreDraw {
                        try {
                            startForegroundService(service)
                        } finally {
                            windowManager.removeView(view)
                        }
                    }
                }
            }
        }
    }
}
typealias TileServiceDismissHandle = WeakReference<KillableTileService>
