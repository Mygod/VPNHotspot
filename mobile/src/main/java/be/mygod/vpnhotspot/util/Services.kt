package be.mygod.vpnhotspot.util

import android.annotation.SuppressLint
import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkRequest
import android.net.TetheringManager
import android.net.wifi.WifiManager
import android.net.wifi.p2p.WifiP2pManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import androidx.annotation.RequiresApi
import androidx.core.content.getSystemService
import timber.log.Timber

object Services {
    private lateinit var contextInit: () -> Context
    val context by lazy { contextInit() }
    fun init(context: () -> Context) {
        contextInit = context
    }

    val mainHandler by lazy { Handler(Looper.getMainLooper()) }
    /**
     * On API 30, one [ConnectivityManager] is cached per process from the first caller's context:
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/core/java/android/app/SystemServiceRegistry.java#350
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/core/java/android/app/SystemServiceRegistry.java#1785
     * A `PROXY_CHANGE` broadcast, sent on every VPN disconnect, that reaches this process before its Application is
     * bound creates it from the system context, whose op package is "android":
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/services/core/java/com/android/server/ConnectivityService.java#7236
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/core/java/android/app/ActivityThread.java#1129
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/core/java/android/app/LoadedApk.java#217
     * Network requests and callbacks then pass that package and fail its uid check with a SecurityException:
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/core/java/android/net/ConnectivityManager.java#3673
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/services/core/java/com/android/server/ConnectivityService.java#5442
     * API 31 defers that proxy update until the Application is bound instead:
     * https://android.googlesource.com/platform/frameworks/base/+/d90d6457fbe44399fc3498982cd5a03e9fbc92c4
     * The cache is never replaced once filled and only the framework can fill it before this runs, so repairing the
     * cached instance's context here once is enough. ART lets the final field be written once it is accessible:
     * https://android.googlesource.com/platform/art/+/android-11.0.0_r1/runtime/native/java_lang_reflect_Field.cc#360
     * The TetheringManager it created from the system context stays, which app code only reaches on API 30 through the
     * last-resort [be.mygod.vpnhotspot.net.TetheringManagerCompat.stopTetheringLegacy] fallback:
     * https://android.googlesource.com/platform/frameworks/base/+/android-11.0.0_r1/core/java/android/net/ConnectivityManager.java#2219
     */
    val connectivity by lazy {
        context.getSystemService<ConnectivityManager>()!!.also { manager ->
            if (Build.VERSION.SDK_INT == 30) try {
                UnblockCentral.ConnectivityManager_mContext.apply {
                    if ((get(manager) as Context).opPackageName != context.opPackageName) set(manager, context)
                }
            } catch (e: ReflectiveOperationException) {
                Timber.w(e)
            } catch (e: IllegalStateException) {    // hidden API exemption failed
                Timber.w(e)
            }
        }
    }
    val p2p by lazy {
        try {
            context.getSystemService<WifiP2pManager>()
        } catch (e: RuntimeException) {
            Timber.w(e)
            null
        }
    }
    val wifi by lazy { context.getSystemService<WifiManager>()!! }
    @get:RequiresApi(30)
    val tethering by lazy { context.getSystemService<TetheringManager>()!! }

    val netd by lazy @SuppressLint("WrongConstant") { context.getSystemService("netd")!! }

    fun registerNetworkCallback(request: NetworkRequest, networkCallback: ConnectivityManager.NetworkCallback) =
        connectivity.registerNetworkCallback(request, networkCallback, mainHandler)
}
