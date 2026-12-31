package io.shadowfilesync.android.system

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import io.shadowfilesync.android.MainActivity
import io.shadowfilesync.android.R
import io.shadowfilesync.android.nativebridge.NativeParser
import io.shadowfilesync.android.nativebridge.SfsNative
import io.shadowfilesync.android.ui.components.FormatUtils
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * Foreground service active whenever a transfer/sync is running or this phone is serving a peer.
 * Holds PARTIAL_WAKE_LOCK + WIFI_MODE_FULL_LOW_LATENCY so Android Doze / Wi-Fi power save
 * never stalls throughput mid-transfer.
 *
 * Uses START_NOT_STICKY + Android 15+ `onTimeout` handling so process kills or 6-hour dataSync
 * quotas never leave zombie notifications or trigger RemoteServiceException crashes.
 */
class TransferForegroundService : Service() {
    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private val mainHandler = Handler(Looper.getMainLooper())
    private val watchExec = Executors.newSingleThreadScheduledExecutor()
    @Volatile
    private var watchTask: ScheduledFuture<*>? = null
    @Volatile
    private var lastStartId: Int = -1
    @Volatile
    private var instanceEpoch: Long = 0L

    override fun onCreate() {
        super.onCreate()
        synchronized(stateLock) {
            instanceEpoch = startEpoch
            activeInstance.set(this)
        }
        ensureChannel(this)
        acquireLocks()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        lastStartId = startId
        if (intent == null || intent.action == ACTION_STOP) {
            synchronized(stateLock) {
                if (instanceEpoch == startEpoch) {
                    running.set(false)
                    startPending.set(false)
                    headlessRequested.set(false)
                }
            }
            cancelHeadlessWatch()
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf(startId)
            return START_NOT_STICKY
        }

        if (intent.action == ACTION_HEADLESS_WATCH) {
            acquireLocks()
            headlessRequested.set(true)
            startHeadlessWatch()
            return START_NOT_STICKY
        }

        val title: String
        val subtitle: String
        val progress: Int
        synchronized(stateLock) {
            instanceEpoch = startEpoch
            activeInstance.set(this)
            title = pendingTitle ?: intent.getStringExtra(EXTRA_TITLE) ?: "ShadowFileSync 正在高速传输"
            subtitle = pendingSubtitle ?: intent.getStringExtra(EXTRA_SUBTITLE) ?: "保持连接与屏幕常亮中"
            progress = pendingProgress ?: intent.getIntExtra(EXTRA_PROGRESS, -1)
        }

        val notification = buildNotification(this, title, subtitle, progress)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
            )
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }

        val shouldStopNow: Boolean
        val shouldWatchHeadless: Boolean
        synchronized(stateLock) {
            startPending.set(false)
            shouldStopNow = stopRequested.get()
            if (shouldStopNow) {
                running.set(false)
                headlessRequested.set(false)
                shouldWatchHeadless = false
            } else {
                running.set(true)
                shouldWatchHeadless = headlessRequested.get()
            }
        }
        if (shouldStopNow) {
            cancelHeadlessWatch()
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf(startId)
            return START_NOT_STICKY
        }

        // Renew PARTIAL_WAKE_LOCK with a 6-hour timeout matching Android 15+ dataSync FGS window.
        acquireLocks()

        // Handle race where Activity finished before async startForegroundService reached onStartCommand!
        if (shouldWatchHeadless) {
            startHeadlessWatch()
        } else {
            cancelHeadlessWatch()
        }
        return START_NOT_STICKY
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        // Required for targetSdk 35+ dataSync foreground services to avoid RemoteServiceException:
        // stopSelf() MUST run promptly on Main without blocking on disk/thread-join JNI calls!
        val wasHeadless: Boolean
        synchronized(stateLock) {
            wasHeadless = headlessRequested.get()
            timedOut.set(true)
            running.set(false)
            startPending.set(false)
            headlessRequested.set(false)
        }
        cancelHeadlessWatch()
        releaseLocks()
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
        // Non-blocking atomic cancel immediately, then offload lock-release/teardown off Main!
        runCatching { SfsNative.nativeCancelActiveJob() }
        timeoutExec.execute {
            runCatching { SfsNative.nativeDisconnectServing() }
            if (wasHeadless) {
                runCatching { SfsNative.nativeLeavePeerView() }
                // Wait briefly for cancelled background transfer threads to unwind before idle shutdown
                repeat(20) {
                    if (!timedOut.get()) return@execute
                    val snap = runCatching {
                        NativeParser.parseSnapshot(SfsNative.nativePollSnapshot()).data
                    }.getOrNull()
                    if (snap == null || !snap.keepScreenOn) {
                        runCatching { SfsNative.nativeShutdownIfIdle() }
                        return@execute
                    }
                    runCatching { Thread.sleep(500L) }
                }
                if (timedOut.get()) {
                    runCatching { SfsNative.nativeShutdownIfIdle() }
                }
            }
        }
    }

    override fun onDestroy() {
        val shouldClearNotification = synchronized(stateLock) {
            val clearedOwner = activeInstance.compareAndSet(this, null)
            val sameEpoch = instanceEpoch == startEpoch
            if (clearedOwner && sameEpoch) {
                running.set(false)
                startPending.set(false)
            }
            clearedOwner && sameEpoch && !running.get() && !startPending.get()
        }
        if (shouldClearNotification) {
            runCatching {
                getSystemService(NotificationManager::class.java)?.cancel(NOTIFICATION_ID)
            }
        }
        cancelHeadlessWatch()
        watchExec.shutdownNow()
        releaseLocks()
        super.onDestroy()
    }

    @Synchronized
    internal fun cancelHeadlessWatch() {
        watchTask?.cancel(false)
        watchTask = null
    }

    @Synchronized
    internal fun startHeadlessWatch(): Boolean {
        if (watchExec.isShutdown) return false
        if (watchTask != null) return true
        val scheduled = runCatching {
            watchExec.scheduleWithFixedDelay({
                runCatching {
                    // UI resumed foreground while watcher was scheduled: stop watching immediately!
                    if (!headlessRequested.get()) {
                        cancelHeadlessWatch()
                        return@runCatching
                    }
                    val res = NativeParser.parseSnapshot(SfsNative.nativePollSnapshot())
                    val snap = res.data
                    if (snap == null || !snap.keepScreenOn) {
                        // Only invoke `nativeShutdownIfIdle()` (NOT `nativeLeavePeerView()`, which was
                        // already run during `onCleared()` handoff): if the UI reopened concurrently,
                        // `in_peer_view == true` safely preserves the foreground session and listener!
                        SfsNative.nativeShutdownIfIdle()
                        val stopInfo = synchronized(stateLock) {
                            if (headlessRequested.get() && !startPending.get()) {
                                headlessRequested.set(false)
                                running.set(false)
                                lastStartId to instanceEpoch
                            } else {
                                null
                            }
                        }
                        if (stopInfo != null) {
                            val (stopId, myEpoch) = stopInfo
                            cancelHeadlessWatch()
                            // Serialize stopForeground() on Main with onStartCommand() and re-verify
                            // epoch so a newly restarted foreground session is never demoted!
                            mainHandler.post {
                                val shouldStop = synchronized(stateLock) {
                                    instanceEpoch == myEpoch &&
                                        startEpoch == myEpoch &&
                                        !running.get() &&
                                        !startPending.get()
                                }
                                if (shouldStop) {
                                    stopForeground(STOP_FOREGROUND_REMOVE)
                                    stopSelf(stopId)
                                }
                            }
                        }
                        return@runCatching
                    }
                    // Keep foreground notification live while running headless
                    val job = snap.activeJob?.takeIf { it.running }
                    val serving = snap.serving
                    val (title, subtitle, pct) = when {
                        job != null -> {
                            val kindLabel = when (job.kind) {
                                "send" -> "正在发送文件"
                                "receive" -> "正在接收文件"
                                "sync" -> "正在同步文件夹"
                                "local-sync" -> "正在同步本地文件夹"
                                else -> "正在传输"
                            }
                            val progressPct = if (job.bytesTotal > 0L) {
                                ((job.bytesDone * 100L) / job.bytesTotal).toInt().coerceIn(0, 100)
                            } else {
                                PROGRESS_INDETERMINATE
                            }
                            val speed = if (job.speedBps > 0L) "  ${FormatUtils.formatSpeed(job.speedBps)}" else ""
                            val file = job.currentFile.ifBlank { "${job.itemsDone}/${job.itemsTotal} 项" }
                            Triple("$kindLabel$speed", file, progressPct)
                        }
                        serving != null -> {
                            Triple(
                                "正在与「${serving.controllerName}」联机",
                                serving.currentActivity.ifBlank { "已连接" },
                                -1,
                            )
                        }
                        else -> Triple("ShadowFileSync 正在后台传输", "保持连接中", PROGRESS_INDETERMINATE)
                    }
                    val notification = buildNotification(this, title, subtitle, pct)
                    synchronized(stateLock) {
                        if (headlessRequested.get() && running.get() && activeInstance.get() === this) {
                            val nm = getSystemService(NotificationManager::class.java)
                            nm.notify(NOTIFICATION_ID, notification)
                        }
                    }
                }
            }, 1L, 1L, TimeUnit.SECONDS)
        }.getOrNull() ?: return false
        watchTask = scheduled
        return true
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun acquireLocks() {
        runCatching {
            val wl = wakeLock ?: run {
                val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
                pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "ShadowFileSync::TransferCPU")
                    .apply { setReferenceCounted(false) }
                    .also { wakeLock = it }
            }
            wl.acquire(WAKE_LOCK_TIMEOUT_MS)
        }
        runCatching {
            val wfl = wifiLock ?: run {
                val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
                val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                } else {
                    @Suppress("DEPRECATION")
                    WifiManager.WIFI_MODE_FULL_HIGH_PERF
                }
                wm.createWifiLock(mode, "ShadowFileSync::TransferWifi")
                    .apply { setReferenceCounted(false) }
                    .also { wifiLock = it }
            }
            if (!wfl.isHeld) {
                wfl.acquire()
            }
        }
    }

    private fun releaseLocks() {
        runCatching { if (wakeLock?.isHeld == true) wakeLock?.release() }
        runCatching { if (wifiLock?.isHeld == true) wifiLock?.release() }
        wakeLock = null
        wifiLock = null
    }

    companion object {
        private const val CHANNEL_ID = "sfs_transfer_channel"
        private const val NOTIFICATION_ID = 4102
        private const val ACTION_UPDATE = "io.shadowfilesync.android.UPDATE_TRANSFER"
        private const val ACTION_HEADLESS_WATCH = "io.shadowfilesync.android.HEADLESS_WATCH"
        private const val ACTION_STOP = "io.shadowfilesync.android.STOP_TRANSFER"
        private const val EXTRA_TITLE = "title"
        private const val EXTRA_SUBTITLE = "subtitle"
        private const val EXTRA_PROGRESS = "progress"
        private const val WAKE_LOCK_TIMEOUT_MS = 6 * 60 * 60 * 1000L
        const val PROGRESS_INDETERMINATE = -2

        private val ipcLock = Any()
        private val stateLock = Any()
        private val timeoutExec = Executors.newSingleThreadExecutor()
        private val running = AtomicBoolean(false)
        private val startPending = AtomicBoolean(false)
        private val stopRequested = AtomicBoolean(false)
        private val headlessRequested = AtomicBoolean(false)
        private val timedOut = AtomicBoolean(false)
        private val bgStartBlocked = AtomicBoolean(false)
        private val activeInstance = AtomicReference<TransferForegroundService?>(null)
        private var startEpoch = 0L
        private var pendingTitle: String? = null
        private var pendingSubtitle: String? = null
        private var pendingProgress: Int? = null

        fun isRunning(): Boolean = synchronized(stateLock) {
            (running.get() || startPending.get()) && !stopRequested.get()
        }

        /** Called when Activity/ViewModel enters foreground to reclaim ownership from headless mode. */
        fun onUiAttached() {
            synchronized(stateLock) {
                headlessRequested.set(false)
                timedOut.set(false)
                bgStartBlocked.set(false)
            }
            activeInstance.get()?.cancelHeadlessWatch()
        }

        /** Clear Android 15+ 6-hour FGS timeout flag when user initiates a new foreground transfer. */
        fun clearTimeoutOnUserAction() {
            synchronized(stateLock) {
                timedOut.set(false)
                bgStartBlocked.set(false)
            }
        }

        private fun ensureChannel(context: Context) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                val nm = context.getSystemService(NotificationManager::class.java)
                val ch = NotificationChannel(
                    CHANNEL_ID,
                    context.getString(R.string.notification_channel_transfer),
                    NotificationManager.IMPORTANCE_LOW,
                ).apply {
                    description = context.getString(R.string.notification_channel_transfer_desc)
                    setShowBadge(false)
                }
                nm.createNotificationChannel(ch)
            }
        }

        private fun buildNotification(
            context: Context,
            title: String,
            subtitle: String,
            progress: Int,
        ): Notification {
            val openIntent = Intent(context, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            }
            val pi = PendingIntent.getActivity(
                context,
                0,
                openIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )

            val builder = NotificationCompat.Builder(context, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_notification_sync)
                .setContentTitle(title)
                .setContentText(subtitle)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setContentIntent(pi)
                .setCategory(NotificationCompat.CATEGORY_PROGRESS)
                .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)

            if (progress in 0..100) {
                builder.setProgress(100, progress, false)
            } else if (progress == PROGRESS_INDETERMINATE) {
                builder.setProgress(0, 0, true)
            }
            return builder.build()
        }

        fun startOrUpdate(context: Context, title: String, subtitle: String, progress: Int) {
            // Fast path when already running: update notification directly without taking ipcLock.
            val fastUpdated = synchronized(stateLock) {
                if (timedOut.get()) return
                if (!running.get() && bgStartBlocked.get()) return
                if (running.get() && !stopRequested.get()) {
                    headlessRequested.set(false)
                    pendingTitle = title
                    pendingSubtitle = subtitle
                    pendingProgress = progress
                    true
                } else {
                    false
                }
            }
            if (fastUpdated) {
                activeInstance.get()?.cancelHeadlessWatch()
                runCatching {
                    ensureChannel(context)
                    val notification = buildNotification(context, title, subtitle, progress)
                    synchronized(stateLock) {
                        if (running.get() && !stopRequested.get()) {
                            val nm = context.getSystemService(NotificationManager::class.java)
                            nm.notify(NOTIFICATION_ID, notification)
                        }
                    }
                }
                return
            }

            // Serialize startForegroundService / stopService Binder IPCs under ipcLock (always
            // acquired outside stateLock) so a stale stop() can never race a newer startOrUpdate().
            synchronized(ipcLock) {
                val alreadyRunning: Boolean
                val alreadyPending: Boolean
                val myEpoch: Long
                synchronized(stateLock) {
                    if (timedOut.get()) return
                    if (!running.get() && bgStartBlocked.get()) return
                    stopRequested.set(false)
                    headlessRequested.set(false)
                    pendingTitle = title
                    pendingSubtitle = subtitle
                    pendingProgress = progress
                    alreadyRunning = running.get()
                    alreadyPending = startPending.get()
                    if (!alreadyRunning && !alreadyPending) {
                        startEpoch++
                        startPending.set(true)
                    }
                    myEpoch = startEpoch
                }
                activeInstance.get()?.cancelHeadlessWatch()
                if (alreadyRunning) {
                    runCatching {
                        ensureChannel(context)
                        val notification = buildNotification(context, title, subtitle, progress)
                        synchronized(stateLock) {
                            if (running.get() && !stopRequested.get()) {
                                val nm = context.getSystemService(NotificationManager::class.java)
                                nm.notify(NOTIFICATION_ID, notification)
                            }
                        }
                    }
                    return
                }
                if (alreadyPending) {
                    return
                }
                val intent = Intent(context, TransferForegroundService::class.java).apply {
                    action = ACTION_UPDATE
                    putExtra(EXTRA_TITLE, title)
                    putExtra(EXTRA_SUBTITLE, subtitle)
                    putExtra(EXTRA_PROGRESS, progress)
                }
                runCatching { ContextCompat.startForegroundService(context, intent) }
                    .onFailure { err ->
                        synchronized(stateLock) {
                            if (startEpoch == myEpoch) {
                                startPending.set(false)
                                headlessRequested.set(false)
                            }
                            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                                err is android.app.ForegroundServiceStartNotAllowedException
                            ) {
                                bgStartBlocked.set(true)
                            }
                        }
                    }
            }
        }

        fun enableHeadlessWatch(context: Context): Boolean {
            synchronized(ipcLock) {
                val inst: TransferForegroundService?
                val isRun: Boolean
                synchronized(stateLock) {
                    if ((!running.get() && !startPending.get()) || stopRequested.get()) {
                        return false
                    }
                    headlessRequested.set(true)
                    inst = activeInstance.get()
                    isRun = running.get()
                }
                if (inst != null) {
                    val ok = inst.startHeadlessWatch()
                    if (!ok) {
                        synchronized(stateLock) {
                            headlessRequested.set(false)
                        }
                    }
                    return ok
                }
                if (isRun) {
                    val intent = Intent(context, TransferForegroundService::class.java).apply {
                        action = ACTION_HEADLESS_WATCH
                    }
                    val ok = runCatching { context.startService(intent) }.isSuccess
                    if (!ok) {
                        synchronized(stateLock) {
                            headlessRequested.set(false)
                        }
                    }
                    return ok
                }
                return true
            }
        }

        fun stop(context: Context) {
            synchronized(ipcLock) {
                val shouldCallStopService = synchronized(stateLock) {
                    val wasPendingOnly = startPending.get() && !running.get()
                    stopRequested.set(true)
                    running.set(false)
                    headlessRequested.set(false)
                    // On Android 8–10 (API 26–29), calling `stopService()` while `startForegroundService()`
                    // has not yet reached `onStartCommand` -> `startForeground()` throws RemoteServiceException.
                    // Keeping `startPending` true lets `onStartCommand` call `startForeground()` and immediately
                    // exit via `shouldStopNow`.
                    if (!wasPendingOnly) {
                        startPending.set(false)
                    }
                    !wasPendingOnly
                }
                activeInstance.get()?.cancelHeadlessWatch()
                if (shouldCallStopService && synchronized(stateLock) { stopRequested.get() }) {
                    val intent = Intent(context, TransferForegroundService::class.java).apply {
                        action = ACTION_STOP
                    }
                    runCatching { context.stopService(intent) }
                }
            }
        }
    }
}
