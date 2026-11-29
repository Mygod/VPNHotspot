package be.mygod.vpnhotspot.root

import android.hardware.wifi.supplicant.IfaceType
import android.os.IHwBinder
import android.os.IHwInterface
import android.os.ServiceSpecificException
import be.mygod.librootkotlinx.ParcelableThrowable
import be.mygod.vpnhotspot.util.callSuper
import be.mygod.vpnhotspot.util.matches
import dalvik.system.PathClassLoader
import java.io.File
import java.lang.reflect.InvocationHandler
import java.lang.reflect.InvocationTargetException
import java.lang.reflect.Method
import java.lang.reflect.Proxy

object SupplicantP2pIface {
    class Hidl12UnsupportedException : UnsupportedOperationException("P2P supplicant HIDL 1.2 missing")
    class P2pInterfaceUnavailableException(message: String = "No framework-owned P2P supplicant interface") :
        IllegalStateException(message)

    /**
     * Android 10's VTS treats this HIDL status as meaning that P2P MAC randomization is unsupported.
     * https://android.googlesource.com/platform/hardware/interfaces/+/android-10.0.0_r1/wifi/supplicant/1.2/vts/functional/supplicant_p2p_iface_hidl_test.cpp#130
     */
    private const val FAILURE_ARGS_INVALID = 2

    private val classLoader by lazy {
        PathClassLoader(listOf(
            // https://android.googlesource.com/platform/frameworks/opt/net/wifi/+/android-10.0.0_r1/service/Android.mk#46
            // https://android.googlesource.com/platform/frameworks/opt/net/wifi/+/android-10.0.0_r1/service/Android.mk#58
            "/system/framework/wifi-service.jar",
            // https://android.googlesource.com/platform/frameworks/opt/net/wifi/+/android-11.0.0_r1/service/Android.bp#101
            // https://android.googlesource.com/platform/frameworks/opt/net/wifi/+/android-11.0.0_r1/service/Android.bp#104
            "/system/framework/service-wifi.jar",
            // https://android.googlesource.com/platform/packages/modules/Wifi/+/refs/heads/android16-qpr2-release/apex/Android.bp#61
            // https://android.googlesource.com/platform/packages/modules/Wifi/+/refs/heads/android16-qpr2-release/apex/Android.bp#146
            // https://android.googlesource.com/platform/packages/modules/Wifi/+/refs/heads/android16-qpr2-release/apex/Android.bp#149
            "/apex/com.android.wifi/javalib/service-wifi.jar",
            // https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/data/etc/platform.xml#222
            "/system/framework/android.hidl.base-V1.0-java.jar",
        ).filter { File(it).isFile }.joinToString(File.pathSeparator), javaClass.classLoader)
    }

    private val supplicantPackage by lazy {
        var missingClass: Throwable? = null
        for (packagePrefix in listOf(
            "com.android.wifi.x.android.hardware.wifi.supplicant",
            "android.hardware.wifi.supplicant",
        )) try {
            return@lazy packagePrefix to Class.forName("$packagePrefix.V1_0.ISupplicant", true, classLoader)
        } catch (e: ClassNotFoundException) {
            missingClass = e
        }
        throw missingClass!!
    }
    private val packagePrefix get() = supplicantPackage.first
    private val iSupplicant get() = supplicantPackage.second

    private val listInterfacesCallback by lazy {
        Class.forName("$packagePrefix.V1_0.ISupplicant\$listInterfacesCallback", true, classLoader)
    }
    private val getInterfaceCallback by lazy {
        Class.forName("$packagePrefix.V1_0.ISupplicant\$getInterfaceCallback", true, classLoader)
    }
    private val iSupplicantIface by lazy { Class.forName("$packagePrefix.V1_0.ISupplicantIface", true, classLoader) }
    private val classIfaceInfo by lazy {
        Class.forName("$packagePrefix.V1_0.ISupplicant\$IfaceInfo", true, classLoader)
    }
    private val iSupplicantP2pIface by lazy {
        Class.forName("$packagePrefix.V1_2.ISupplicantP2pIface", true, classLoader)
    }
    private val classSupplicantStatus by lazy {
        Class.forName("$packagePrefix.V1_0.SupplicantStatus", true, classLoader)
    }
    private val listInterfaces by lazy { iSupplicant.getDeclaredMethod("listInterfaces", listInterfacesCallback) }
    private val getInterface by lazy {
        iSupplicant.getDeclaredMethod("getInterface", classIfaceInfo, getInterfaceCallback)
    }
    private val asInterface by lazy {
        Class.forName("$packagePrefix.V1_0.ISupplicantP2pIface", true, classLoader).getDeclaredMethod(
            "asInterface", IHwBinder::class.java)
    }
    private val castFrom by lazy { iSupplicantP2pIface.getDeclaredMethod("castFrom", IHwInterface::class.java) }
    private val addGroup by lazy {
        iSupplicantP2pIface.getDeclaredMethod("addGroup_1_2", ArrayList::class.java, String::class.java,
            Boolean::class.javaPrimitiveType, Int::class.javaPrimitiveType, ByteArray::class.java,
            Boolean::class.javaPrimitiveType)
    }
    private val setMacRandomization by lazy {
        iSupplicantP2pIface.getDeclaredMethod("setMacRandomization", Boolean::class.javaPrimitiveType)
    }
    /**
     * The generated no-argument `getService()` looks up the `default` instance without retrying, and the native
     * lookup throws [NoSuchElementException] when hwservicemanager has no registered supplicant HIDL service, e.g.
     * once the framework has terminated `wpa_supplicant` after tearing down its last client-mode interface.
     * The framework's own P2P HIDL HAL treats that exception as the supplicant being unavailable.
     *
     * https://android.googlesource.com/platform/system/tools/hidl/+/android-10.0.0_r1/generateJava.cpp#97
     * https://android.googlesource.com/platform/system/tools/hidl/+/android-10.0.0_r1/generateJava.cpp#122
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/java/android/os/HwBinder.java#83
     * https://android.googlesource.com/platform/system/libhidl/+/android-10.0.0_r1/transport/ServiceManagement.cpp#803
     * https://android.googlesource.com/platform/system/hwservicemanager/+/android-10.0.0_r1/ServiceManager.cpp#269
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/jni/android_os_HwBinder.cpp#328
     * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/jni/android_os_HwParcel.cpp#93
     * https://android.googlesource.com/platform/frameworks/opt/net/wifi/+/android-10.0.0_r1/service/java/com/android/server/wifi/WifiNative.java#391
     * https://android.googlesource.com/platform/frameworks/opt/net/wifi/+/android-10.0.0_r1/service/java/com/android/server/wifi/p2p/SupplicantP2pIfaceHal.java#438
     */
    private val getService by lazy { iSupplicant.getDeclaredMethod("getService") }
    private val name by lazy { classIfaceInfo.getDeclaredField("name") }
    private val type by lazy { classIfaceInfo.getDeclaredField("type") }
    private val code by lazy { classSupplicantStatus.getDeclaredField("code") }
    private val debugMessage by lazy { classSupplicantStatus.getDeclaredField("debugMessage") }
    /**
     * HIDL status codes share their values with the AIDL `SupplicantStatusCode`, so a failed status is thrown in the
     * shape the AIDL backend reports it in, letting callers classify both backends alike. In particular,
     * wpa_supplicant reports a failed group addition as `FAILURE_UNKNOWN` on both backends.
     *
     * https://android.googlesource.com/platform/hardware/interfaces/+/refs/tags/android-10.0.0_r1/wifi/supplicant/1.0/types.hal#21
     * https://android.googlesource.com/platform/hardware/interfaces/+/refs/tags/android-10.0.0_r1/wifi/supplicant/1.0/types.hal#47
     * https://android.googlesource.com/platform/hardware/interfaces/+/refs/tags/android-12.0.0_r1/wifi/supplicant/1.4/types.hal#84
     * https://android.googlesource.com/platform/hardware/interfaces/+/refs/tags/android-13.0.0_r1/wifi/supplicant/aidl/aidl_api/android.hardware.wifi.supplicant/1/android/hardware/wifi/supplicant/SupplicantStatusCode.aidl#36
     * https://android.googlesource.com/platform/external/wpa_supplicant_8/+/refs/tags/android-10.0.0_r1/wpa_supplicant/hidl/1.2/p2p_iface.cpp#1656
     * https://android.googlesource.com/platform/external/wpa_supplicant_8/+/refs/tags/android-13.0.0_r1/wpa_supplicant/aidl/p2p_iface.cpp#1918
     * https://android.googlesource.com/platform/external/wpa_supplicant_8/+/refs/tags/android-17.0.0_r1/wpa_supplicant/aidl/p2p_iface.cpp#1890
     */
    private inline fun requireSuccess(status: Any?, operation: String) = code.getInt(status).let { code ->
        if (code != 0) throw ServiceSpecificException(code,
            "P2P supplicant HIDL $operation failed: $code (${debugMessage[status]})")
    }

    /**
     * Android 10's named P2P group path casts to HIDL 1.2 and calls `addGroup_1_2`;
     * older HIDL 1.0/1.1 cannot carry SSID/passphrase/frequency arguments.
     *
     * Android 10 packages the generated supplicant HIDL classes into `wifi-service.jar` under
     * their original package names. Android 11+ Wi-Fi module builds jarjar the same generated
     * classes into `com.android.wifi.x.*` inside `service-wifi.jar`.
     *
     * https://android.googlesource.com/platform/frameworks/opt/net/wifi/+/android-10.0.0_r1/service/Android.mk#46
     * https://android.googlesource.com/platform/frameworks/opt/net/wifi/+/android-11.0.0_r1/service/Android.bp#79
     * https://android.googlesource.com/platform/packages/modules/Wifi/+/refs/heads/android16-qpr2-release/framework/jarjar-rules.txt#141
     * https://android.googlesource.com/platform/packages/modules/Wifi/+/refs/heads/android16-qpr2-release/service/java/com/android/server/wifi/p2p/SupplicantP2pIfaceHalHidlImpl.java#1406
     * https://android.googlesource.com/platform/hardware/interfaces/+/android-10.0.0_r1/wifi/supplicant/1.2/ISupplicantP2pIface.hal#68
     */
    fun addGroup(ssid: ByteArray, passphrase: String, frequency: Int, randomizeMac: Boolean):
            RepeaterCommands.MacRandomizationResult {
        val supplicant = try {
            getService(null)
        } catch (e: InvocationTargetException) {
            if (e.targetException !is NoSuchElementException) throw e
            throw P2pInterfaceUnavailableException("P2P supplicant HIDL service unavailable")
                .initCause(e.targetException)
        }
        var ifaces: ArrayList<*>? = null
        listInterfaces(supplicant, Proxy.newProxyInstance(classLoader, arrayOf(listInterfacesCallback),
            object : InvocationHandler {
                override fun invoke(proxy: Any, method: Method, args: Array<out Any?>?) = when {
                    method.matches("onValues", classSupplicantStatus, ArrayList::class.java) -> {
                        requireSuccess(args!![0], "listInterfaces")
                        ifaces = args[1] as ArrayList<*>?
                        null
                    }
                    else -> callSuper(listInterfacesCallback, proxy, method, args)
                }
            }))
        val p2pInfo = ifaces!!.firstOrNull { it != null && type.getInt(it) == IfaceType.P2P }
            ?: throw P2pInterfaceUnavailableException()
        val p2pName = name[p2pInfo]
        var iface: IHwInterface? = null
        getInterface(supplicant, p2pInfo, Proxy.newProxyInstance(classLoader, arrayOf(getInterfaceCallback),
            object : InvocationHandler {
                override fun invoke(proxy: Any, method: Method, args: Array<out Any?>?) = when {
                    method.matches("onValues", classSupplicantStatus, iSupplicantIface) -> {
                        requireSuccess(args!![0], "getInterface($p2pName)")
                        iface = args[1] as IHwInterface
                        null
                    }
                    else -> callSuper(getInterfaceCallback, proxy, method, args)
                }
            }))
        val p2pIface = castFrom(null, asInterface(null, iface!!.asBinder()))
            ?: throw Hidl12UnsupportedException()
        val macRandomizationResult = try {   // best-effort: keep group creation working even if this transaction is unavailable
            val status = setMacRandomization(p2pIface, randomizeMac)
            if (code.getInt(status) == FAILURE_ARGS_INVALID) {
                RepeaterCommands.MacRandomizationResult.Unsupported(randomizeMac)
            } else {
                requireSuccess(status, "setMacRandomization")
                RepeaterCommands.MacRandomizationResult.Applied()
            }
        } catch (e: Exception) {
            RepeaterCommands.MacRandomizationResult.Failure(ParcelableThrowable(e))
        }
        try {
            requireSuccess(addGroup(p2pIface,
                ArrayList<Byte>(ssid.size).apply { for (b in ssid) add(b) },
                passphrase, true, frequency, ByteArray(6), false), "addGroup_1_2")
            return macRandomizationResult
        } catch (e: Throwable) {
            (macRandomizationResult as? RepeaterCommands.MacRandomizationResult.Failure)?.error?.unwrap()?.let {
                e.addSuppressed(it.cause ?: it)
            }
            throw e
        }
    }
}
