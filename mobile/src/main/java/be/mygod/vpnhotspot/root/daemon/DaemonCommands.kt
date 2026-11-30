package be.mygod.vpnhotspot.root.daemon

import android.os.ParcelFileDescriptor
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import be.mygod.librootkotlinx.ParcelableBoolean
import be.mygod.librootkotlinx.ParcelableInt
import be.mygod.librootkotlinx.RootCommand
import be.mygod.librootkotlinx.io.pid
import be.mygod.librootkotlinx.io.startPipes
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.parcelize.Parcelize
import java.io.File
import java.io.FileNotFoundException

/**
 * Starts the daemon and returns its pid without waiting for it.
 * The root process may be closed while the daemon keeps running, so the pid is the handle [KillDaemon] takes.
 */
@Parcelize
data class RunDaemon(
    private val command: List<String>,
    private val socketName: String,
    private val stdout: ParcelFileDescriptor,
    private val stderr: ParcelFileDescriptor,
) : RootCommand<ParcelableInt> {
    override suspend fun execute() = stdout.use { stdout ->
        stderr.use { stderr ->
            ParcelableInt(ProcessBuilder(command + socketName).apply {
                environment()["RUST_BACKTRACE"] = "1"
                redirectInput(ProcessBuilder.Redirect.from(File("/dev/null")))
                // Opened before fork, then dup2'd onto the child stdio fds.
                redirectOutput(ProcessBuilder.Redirect.to(File("/proc/self/fd/${stdout.fd}")))
                redirectError(ProcessBuilder.Redirect.to(File("/proc/self/fd/${stderr.fd}")))
            }.startPipes(stdin = false, stdout = false, stderr = false).process.pid)
        }
    }
}

/**
 * Sends [signal] to the daemon that [RunDaemon] started as [pid] and to the children in its process group, and returns
 * whether it did.
 * [socketName] is unique per launch and is the daemon's last argument, so a process that reused the pid is left alone.
 *
 * The daemon leads its own process group, which its children inherit.
 * Linux keeps a pid allocated while any process still uses it as a process group ID
 * (android-4.9-q https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/kernel/pid.c#412, android-mainline https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/kernel/pid.c#415), so while [pid] is the live
 * daemon, group [pid] can only be its own.
 * If the daemon could not become a group leader, that group does not exist and `kill(-pid)` fails with `ESRCH`
 * (android-4.9-q https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/kernel/signal.c#1341, android-mainline https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/kernel/signal.c#1430), so only the daemon is
 * signalled.
 */
@Parcelize
data class KillDaemon(private val pid: Int, private val socketName: String, private val signal: Int) :
    RootCommand<ParcelableBoolean> {
    override suspend fun execute() = withContext(Dispatchers.IO) {
        val arguments = try {
            File("/proc/$pid/cmdline").readText().split('\u0000')
        } catch (_: FileNotFoundException) {
            return@withContext ParcelableBoolean(false)
        }
        ParcelableBoolean(socketName in arguments && (kill(-pid) || kill(pid)))
    }

    private fun kill(target: Int) = try {
        Os.kill(target, signal)
        true
    } catch (e: ErrnoException) {
        if (e.errno != OsConstants.ESRCH) throw e
        false
    }
}
