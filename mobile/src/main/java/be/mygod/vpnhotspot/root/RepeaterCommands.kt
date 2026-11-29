package be.mygod.vpnhotspot.root

import android.hardware.wifi.common.OuiKeyedData
import android.hardware.wifi.supplicant.IfaceType
import android.hardware.wifi.supplicant.KeyMgmtMask
import android.hardware.wifi.supplicant.P2pAddGroupConfigurationParams
import android.net.MacAddress
import android.net.wifi.ScanResult
import android.net.wifi.p2p.WifiP2pManager
import android.os.Looper
import android.os.Parcelable
import android.os.RemoteException
import android.os.ServiceSpecificException
import androidx.annotation.RequiresApi
import be.mygod.librootkotlinx.ParcelableInt
import be.mygod.librootkotlinx.ParcelableList
import be.mygod.librootkotlinx.ParcelableThrowable
import be.mygod.librootkotlinx.RootCommand
import be.mygod.vpnhotspot.net.wifi.WifiP2pManagerHelper.requestDeviceAddress
import be.mygod.vpnhotspot.net.wifi.WifiP2pManagerHelper.requestPersistentGroupInfo
import be.mygod.vpnhotspot.net.wifi.WifiP2pManagerHelper.setVendorElements
import be.mygod.vpnhotspot.util.CrashlyticsKeyProvider
import be.mygod.vpnhotspot.util.Services
import be.mygod.vpnhotspot.util.getRootCause
import com.google.firebase.crashlytics.CustomKeysAndValues
import kotlinx.parcelize.Parcelize

object RepeaterCommands {
    @Parcelize
    class RequestDeviceAddress : RootCommand<MacAddress?> {
        override suspend fun execute() = Services.p2p!!.run { requestDeviceAddress(obtainChannel()) }
    }

    @Parcelize
    class RequestPersistentGroupInfo : RootCommand<ParcelableList> {
        override suspend fun execute() = Services.p2p!!.run {
            ParcelableList(requestPersistentGroupInfo(obtainChannel()).toList())
        }
    }

    @Parcelize
    @RequiresApi(33)
    data class SetVendorElements(private val ve: List<ScanResult.InformationElement>) : RootCommand<ParcelableInt?> {
        override suspend fun execute() = Services.p2p!!.run {
            setVendorElements(obtainChannel(), ve)?.let { ParcelableInt(it) }
        }
    }

    /**
     * What the live supplicant backend can carry, so the UI can disable unrepresentable options and group creation
     * can fail with a specific error. [aidlVersion] is the AIDL `interfaceVersion`, or null when only the legacy
     * HIDL HAL is present. WPA3 key management, the 6 GHz band shorthand and vendor data all arrived in AIDL v3.
     */
    @Parcelize
    data class SupplicantCapability(val aidlVersion: Int?) : Parcelable {
        inline val aidlV3 get() = aidlVersion != null && aidlVersion >= 3
        val label get() = if (aidlVersion == null) "HIDL" else "AIDL v$aidlVersion"
    }

    @Parcelize
    class QuerySupplicantCapability : RootCommand<SupplicantCapability> {
        override suspend fun execute() = SupplicantCapability(SupplicantAidl.instance?.interfaceVersion)
    }

    @Parcelize
    sealed class MacRandomizationResult : Parcelable {
        @Parcelize
        class Applied : MacRandomizationResult()
        @Parcelize
        data class Unsupported(val enableRequested: Boolean) : MacRandomizationResult()
        @Parcelize
        data class Failure(val error: ParcelableThrowable) : MacRandomizationResult()
    }

    /**
     * A failed [AddPersistentGroupWithConfig], carrying what the supplicant was asked for and the backend it went
     * through into the Crashlytics report. Being a [RemoteException], it stays transparent to [getRootCause], so
     * messages and failure classification still see the backend's own exception. The SSID and passphrase are user
     * data and stay out of the report.
     */
    class AddGroupException(
        private val backend: String,
        private val frequencyMHzOrBand: Int,
        private val keyMgmtMask: Int,
        private val randomizeMac: Boolean,
        cause: Exception,
    ) : RemoteException(cause.message), CrashlyticsKeyProvider {
        /**
         * How the framework group that the app process falls back to turned out: `created`, or the framework's
         * failure reason. Set in the app process, since the fallback only runs after this has crossed from root.
         */
        var fallback: String? = null

        init {
            initCause(cause)
        }

        override val crashlyticsKeys get() = CustomKeysAndValues.Builder().apply {
            putString("supplicant.backend", backend)
            putInt("supplicant.frequencyMHzOrBand", frequencyMHzOrBand)
            putInt("supplicant.keyMgmtMask", keyMgmtMask)
            putBoolean("supplicant.randomizeMac", randomizeMac)
            fallback?.let { putString("supplicant.fallback", it) }
            // the Timber tree only falls back to this key without a provider
            (cause?.getRootCause() as? ServiceSpecificException)?.let {
                putInt("android.serviceSpecific.errorCode", it.errorCode)
            }
        }.build()
    }

    @Parcelize
    class AddPersistentGroupWithConfig(
        private val ssid: ByteArray,
        private val passphrase: String,
        private val frequency: Int,
        private val keyMgmtMask: Int,
        private val randomizeMac: Boolean,
        private val vendorData: Array<OuiKeyedData>,
    ) : RootCommand<MacRandomizationResult> {
        override suspend fun execute(): MacRandomizationResult {
            val aidl = SupplicantAidl.instance
            val capability = SupplicantCapability(aidl?.interfaceVersion)
            if (!capability.aidlV3) {
                require(keyMgmtMask == KeyMgmtMask.WPA_PSK) {
                    "WPA3 is not supported by the ${capability.label} supplicant backend"
                }
                require(frequency != 6) {
                    "6 GHz automatic channel is not supported by the ${capability.label} supplicant backend"
                }
                require(vendorData.isEmpty()) {
                    "Vendor data is not supported by the ${capability.label} supplicant backend"
                }
            }
            try {
                if (aidl == null) return SupplicantP2pIface.addGroup(ssid, passphrase, frequency, randomizeMac)
                val p2pIface = aidl.listInterfaces().firstOrNull { it.type == IfaceType.P2P }?.let {
                    aidl.getP2pInterface(it.name)
                } ?: throw SupplicantP2pIface.P2pInterfaceUnavailableException()
                val macRandomizationResult = try { // best-effort, matching Framework mode's MAC randomization behaviour
                    p2pIface.setMacRandomization(randomizeMac)
                    MacRandomizationResult.Applied()
                } catch (e: Exception) {
                    MacRandomizationResult.Failure(ParcelableThrowable(e))
                }
                try {
                    if (p2pIface.interfaceVersion < 3) @Suppress("DEPRECATION") {
                        p2pIface.addGroupWithConfig(ssid, passphrase, true, frequency, ByteArray(6), false)
                    } else p2pIface.addGroupWithConfigurationParams(P2pAddGroupConfigurationParams().also {
                        it.ssid = ssid
                        it.passphrase = passphrase
                        it.isPersistent = true
                        it.frequencyMHzOrBand = frequency
                        it.goInterfaceAddress = ByteArray(6)
                        it.keyMgmtMask = keyMgmtMask
                        if (vendorData.isNotEmpty()) it.vendorData = vendorData
                    })
                    return macRandomizationResult
                } catch (e: Throwable) {
                    (macRandomizationResult as? MacRandomizationResult.Failure)?.error?.unwrap()?.let {
                        e.addSuppressed(it.cause ?: it)
                    }
                    throw e
                }
            } catch (e: Exception) {
                throw AddGroupException(capability.label, frequency, keyMgmtMask, randomizeMac, e)
            }
        }
    }

    private var channel: WifiP2pManager.Channel? = null
    private fun WifiP2pManager.obtainChannel(): WifiP2pManager.Channel {
        channel?.let { return it }
        return initialize(Services.context, Looper.getMainLooper()) { channel = null }.also {
            channel = it    // cache the instance until invalidated
        }
    }
}
