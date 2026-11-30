package android.os;

/**
 * Compile-only system API used to preserve Binder service status in per-event Crashlytics keys and to classify
 * narrowly expected service failures.
 * HIDL supplicant statuses are thrown as this too, so that they are classified like their AIDL counterparts.
 *
 * <p>Descriptor: {@code Landroid/os/ServiceSpecificException;->errorCode:I,sdk,system-api,test-api}</p>
 *
 * <p>Descriptor: {@code Landroid/os/ServiceSpecificException;-><init>(ILjava/lang/String;)V,sdk,test-api}</p>
 *
 * <p>Sources:
 * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/java/android/os/ServiceSpecificException.java#35
 * https://android.googlesource.com/platform/frameworks/base/+/1cdfff555f4a21f71ccc978290e2e212e2f8b168/core/java/android/os/ServiceSpecificException.java#38
 * https://android.googlesource.com/platform/frameworks/base/+/android-10.0.0_r1/core/java/android/os/ServiceSpecificException.java#38
 * https://android.googlesource.com/platform/frameworks/base/+/1cdfff555f4a21f71ccc978290e2e212e2f8b168/core/java/android/os/ServiceSpecificException.java#41
 * </p>
 */
public class ServiceSpecificException extends RuntimeException {
    public final int errorCode;

    public ServiceSpecificException(int errorCode, String message) {
        this.errorCode = errorCode;
    }

    public ServiceSpecificException(int errorCode) {
        this.errorCode = errorCode;
    }
}
