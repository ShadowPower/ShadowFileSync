package io.shadowfilesync.android.viewmodel

import android.Manifest
import android.app.Application
import android.content.pm.PackageManager
import android.os.Build
import android.os.Environment
import androidx.compose.runtime.Immutable
import androidx.core.content.ContextCompat
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import io.shadowfilesync.android.nativebridge.ActiveSession
import io.shadowfilesync.android.nativebridge.DirPage
import io.shadowfilesync.android.nativebridge.NativeParser
import io.shadowfilesync.android.nativebridge.RootsInfo
import io.shadowfilesync.android.nativebridge.SavedSyncTask
import io.shadowfilesync.android.nativebridge.SfsNative
import io.shadowfilesync.android.nativebridge.Snapshot
import io.shadowfilesync.android.nativebridge.SyncActionItem
import io.shadowfilesync.android.nativebridge.SyncDeletionMode
import io.shadowfilesync.android.nativebridge.SyncMode
import io.shadowfilesync.android.nativebridge.SyncOptionsConfig
import io.shadowfilesync.android.nativebridge.SyncPreview
import org.json.JSONObject
import io.shadowfilesync.android.system.NetworkHelper
import io.shadowfilesync.android.system.TransferForegroundService
import io.shadowfilesync.android.ui.components.FormatUtils
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

enum class MainTab { CONNECT, TRANSFER, SETTINGS }

enum class TransferScope { LOCAL_SYNC, REMOTE }

enum class TransferSubTab { SEND, PULL, DIR_SYNC }

enum class WizardStep { HOME, FOLDERS, RULES, PREVIEW, RUNNING }

enum class BrowserTarget {
    SEND_LOCAL_ITEMS,
    SEND_REMOTE_DIR,
    PULL_REMOTE_ITEMS,
    PULL_LOCAL_DIR,
    SYNC_LOCAL_DIR,
    SYNC_REMOTE_DIR,
    LOCAL_SYNC_LEFT_DIR,
    LOCAL_SYNC_RIGHT_DIR,
    WIZARD_LEFT_DIR,
    WIZARD_RIGHT_DIR,
    ADD_RESTRICTED_ROOT,
}

@Immutable
data class SyncWizardState(
    val step: WizardStep = WizardStep.HOME,
    val taskId: String = "",
    val taskName: String = "",
    val isLocal: Boolean = true,
    val peerDeviceId: String = "",
    val peerDeviceName: String = "",
    val leftDir: String = "",
    val rightDir: String = "",
    val options: SyncOptionsConfig = SyncOptionsConfig(),
    val preview: SyncPreview? = null,
    val previewLoading: Boolean = false,
    val previewMutating: Boolean = false,
    val startingSync: Boolean = false,
    val previewFilter: String = "diff",
    val previewSearch: String = "",
    val previewItems: List<SyncActionItem> = emptyList(),
    val previewTotalMatched: Int = 0,
    val previewHasMore: Boolean = false,
    val previewLoadingMore: Boolean = false,
    val runningJobId: Long = 0L,
)

@Immutable
data class BrowserState(
    val target: BrowserTarget,
    val remoteDeviceId: String? = null,
    val title: String,
    val pickFolder: Boolean,
    val multiSelect: Boolean,
    val loading: Boolean = true,
    val error: String? = null,
    val notice: String? = null,
    val roots: RootsInfo? = null,
    val currentPath: String = "",
    val lastAttemptedPath: String? = null,
    val page: DirPage? = null,
    val showHidden: Boolean = false,
    val searchQuery: String = "",
    val selectedNames: Set<String> = emptySet(),
)

@Immutable
data class AppUiState(
    val initialized: Boolean = false,
    val currentTab: MainTab = MainTab.CONNECT,
    val transferScope: TransferScope = TransferScope.LOCAL_SYNC,
    val transferSubTab: TransferSubTab = TransferSubTab.SEND,
    val hasAllFilesAccess: Boolean = true,
    val snapshot: Snapshot = Snapshot(),
    val snackbarMessage: String? = null,
    // Remote Transfer & Sync workspace state
    val selectedSessionId: String? = null,
    val sendLocalPaths: List<String> = emptyList(),
    val sendRemoteDir: String = "",
    val sendOverwrite: Boolean = true,
    val pullRemoteRoot: String = "",
    val pullRemoteRels: List<String> = emptyList(),
    val pullLocalDir: String = defaultDownloadDir(),
    val syncLocalDir: String = "",
    val syncRemoteDir: String = "",
    val syncMode: SyncMode = SyncMode.TWO_WAY,
    val syncPreview: SyncPreview? = null,
    val syncPreviewLoading: Boolean = false,
    // Offline Local-to-Local Folder Sync state
    val localSyncLeftDir: String = "",
    val localSyncRightDir: String = "",
    val localSyncMode: SyncMode = SyncMode.TWO_WAY,
    val localSyncPreview: SyncPreview? = null,
    val localSyncPreviewLoading: Boolean = false,
    // Guided Desktop-Parity Sync Wizard & Saved Tasks
    val savedTasks: List<SavedSyncTask> = emptyList(),
    val wizard: SyncWizardState = SyncWizardState(),
    val browser: BrowserState? = null,
)

private fun defaultDownloadDir(): String {
    val dl = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
    return File(dl, "ShadowFileSync").absolutePath
}

class MainViewModel(application: Application) : AndroidViewModel(application) {
    private val app = application
    private val networkHelper = NetworkHelper(application)

    private val _uiState = MutableStateFlow(
        AppUiState(hasAllFilesAccess = checkAllFilesAccess()),
    )
    val uiState: StateFlow<AppUiState> = _uiState.asStateFlow()

    private val coreReady = CompletableDeferred<Unit>()
    @Volatile
    private var wantForeground = false
    private var pollJob: Job? = null
    private val pollNowSignal = Channel<Unit>(Channel.CONFLATED)
    private var browserLoadJob: Job? = null
    private var previewJob: Job? = null
    private var previewPageJob: Job? = null
    private var previewCancelJob: Job? = null
    private val browserReqSeq = AtomicLong(0L)
    private val previewReqSeq = AtomicLong(0L)
    private val previewPageReqSeq = AtomicLong(0L)
    private val previewMutationMutex = Mutex()
    private val previewMutationLock = Any()
    private var mutatingPreviewId = 0L
    private var mutatingPreviewCount = 0
    private val startingWizardSync = AtomicBoolean(false)
    private val startingTransfers = AtomicInteger(0)
    private var lastNotificationMs = 0L
    private var lastSeenNotice = ""

    init {
        activeViewModels.incrementAndGet()
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.attachContext(app)
            val dataDir = File(app.filesDir, "sfs_data").apply { mkdirs() }
            val modelName = buildFriendlyDeviceName()
            SfsNative.nativeInit(dataDir.absolutePath, modelName)
            loadSavedSyncTasksInternal()
            nativeLifecycleMutex.withLock {
                if (wantForeground) {
                    networkHelper.refreshInterfaces()
                    SfsNative.nativeEnterPeerView()
                    networkHelper.start()
                    peerViewActive = true
                    startPollingLocked()
                }
            }
            coreReady.complete(Unit)
            _uiState.update { it.copy(initialized = true) }
        }
    }

    private var peerViewActive = false

    private fun buildFriendlyDeviceName(): String {
        val brand = Build.BRAND?.trim().orEmpty()
        val model = Build.MODEL?.trim().orEmpty()
        return when {
            model.isEmpty() -> "Android 设备"
            brand.isNotEmpty() && !model.startsWith(brand, ignoreCase = true) ->
                "${brand.replaceFirstChar { it.uppercase() }} $model"
            else -> model
        }
    }

    fun checkAllFilesAccess(): Boolean =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            Environment.isExternalStorageManager()
        } else {
            val readOk = ContextCompat.checkSelfPermission(
                app,
                Manifest.permission.READ_EXTERNAL_STORAGE,
            ) == PackageManager.PERMISSION_GRANTED
            val writeOk = ContextCompat.checkSelfPermission(
                app,
                Manifest.permission.WRITE_EXTERNAL_STORAGE,
            ) == PackageManager.PERMISSION_GRANTED
            readOk && writeOk
        }

    fun refreshStoragePermission() {
        _uiState.update { it.copy(hasAllFilesAccess = checkAllFilesAccess()) }
    }

    fun onForegroundChanged(inForeground: Boolean) {
        wantForeground = inForeground
        if (inForeground) {
            TransferForegroundService.onUiAttached()
        } else {
            // Synchronously start FGS BEFORE Activity.onStop() returns so Android 12+ never
            // rejects a delayed Dispatchers.IO start with ForegroundServiceStartNotAllowedException!
            val cur = _uiState.value
            val snap = cur.snapshot
            val hasActiveWork = snap.keepScreenOn ||
                cur.wizard.previewLoading ||
                startingTransfers.get() > 0 ||
                snap.pendingIncoming != null ||
                snap.outgoingConnect != null
            if (hasActiveWork && !TransferForegroundService.isRunning()) {
                TransferForegroundService.startOrUpdate(
                    context = app,
                    title = "ShadowFileSync 保持联机中",
                    subtitle = "正在等待配对或传输完成",
                    progress = TransferForegroundService.PROGRESS_INDETERMINATE,
                )
            }
        }
        viewModelScope.launch(Dispatchers.IO) {
            coreReady.await()
            nativeLifecycleMutex.withLock {
                if (wantForeground) {
                    TransferForegroundService.onUiAttached()
                    networkHelper.refreshInterfaces()
                    SfsNative.nativeEnterPeerView()
                    networkHelper.start()
                    peerViewActive = true
                    if (pollJob?.isActive != true) {
                        startPollingLocked()
                    } else {
                        triggerPollNow()
                    }
                } else {
                    // Poll a fresh native snapshot (not just cached UI state) so an auto-accepted
                    // trusted peer that connected during an 800ms idle poll gap never loses its
                    // poll loop or ForegroundService when backgrounding!
                    val freshSnap = runCatching {
                        NativeParser.parseSnapshot(SfsNative.nativePollSnapshot()).data
                    }.getOrNull() ?: _uiState.value.snapshot
                    val cur = _uiState.value
                    val hasActiveWork = freshSnap.keepScreenOn ||
                        cur.wizard.previewLoading ||
                        startingTransfers.get() > 0 ||
                        freshSnap.pendingIncoming != null ||
                        freshSnap.outgoingConnect != null
                    if (hasActiveWork) {
                        if (!TransferForegroundService.isRunning()) {
                            TransferForegroundService.startOrUpdate(
                                context = app,
                                title = "ShadowFileSync 保持联机中",
                                subtitle = "正在等待配对或传输完成",
                                progress = TransferForegroundService.PROGRESS_INDETERMINATE,
                            )
                        }
                        if (pollJob?.isActive != true) {
                            startPollingLocked()
                        } else {
                            triggerPollNow()
                        }
                    } else {
                        if (peerViewActive) {
                            peerViewActive = false
                            SfsNative.nativeLeavePeerView()
                            networkHelper.stop()
                        }
                        // Stop background JNI polling when completely idle to save battery & GC.
                        pollJob?.cancel()
                        pollJob = null
                    }
                }
            }
        }
    }

    private fun triggerPollNow() {
        pollNowSignal.trySend(Unit)
    }

    private fun startPollingLocked() {
        pollJob?.cancel()
        pollJob = viewModelScope.launch(Dispatchers.IO) {
            val selfJob = coroutineContext[Job]
            while (isActive) {
                val res = NativeParser.parseSnapshot(SfsNative.nativePollSnapshot())
                if (res.ok && res.data != null) {
                    val snap = res.data
                    var didInvalidatePreview = false
                    var shouldClearNativePreview = false
                    var closedDisconnectedBrowser = false
                    var jobJustCompleted = false
                    val notice = if (snap.lastNotice.isBlank()) {
                        lastSeenNotice = ""
                        null
                    } else if (snap.lastNotice != lastSeenNotice) {
                        lastSeenNotice = snap.lastNotice
                        snap.lastNotice
                    } else null
                    _uiState.update { cur ->
                        didInvalidatePreview = false
                        shouldClearNativePreview = false
                        closedDisconnectedBrowser = false
                        val prevJob = cur.snapshot.activeJob
                        val nowJob = snap.activeJob
                        jobJustCompleted = nowJob != null &&
                            !nowJob.running &&
                            nowJob.completed &&
                            (prevJob == null || prevJob.jobId != nowJob.jobId || !prevJob.completed)
                        val chosenId = when {
                            cur.selectedSessionId != null &&
                                snap.activeSessions.any { it.deviceId == cur.selectedSessionId } ->
                                cur.selectedSessionId
                            snap.activeSessions.isNotEmpty() -> snap.activeSessions.first().deviceId
                            else -> null
                        }
                        val changedPeer = chosenId != cur.selectedSessionId
                        val activeSess = snap.activeSessions.find { it.deviceId == chosenId }
                        val adjustedSyncMode = normalizeModeForReadOnly(
                            cur.syncMode,
                            activeSess?.readOnly == true,
                        )
                        val adjustedSubTab = if (activeSess?.readOnly == true &&
                            cur.transferSubTab == TransferSubTab.SEND
                        ) {
                            TransferSubTab.PULL
                        } else {
                            cur.transferSubTab
                        }
                        val invalidPreview = changedPeer || adjustedSyncMode != cur.syncMode
                        if (invalidPreview) {
                            didInvalidatePreview = true
                            if (cur.syncPreview != null || cur.syncPreviewLoading) {
                                shouldClearNativePreview = true
                            }
                        }
                        val browserDisconnected = cur.browser?.remoteDeviceId != null &&
                            snap.activeSessions.none { it.deviceId == cur.browser.remoteDeviceId }
                        if (browserDisconnected) {
                            closedDisconnectedBrowser = true
                        }
                        // Bind newly connected peers automatically ONLY on Step 1 (FOLDERS),
                        // prioritizing sessions that just arrived. On RULES/PREVIEW, never
                        // silently switch peers if the bound peer disconnects — cancel preview!
                        val prevSessionIds = cur.snapshot.activeSessions.mapTo(HashSet()) { it.deviceId }
                        var wizardReadOnlyNotice: String? = null
                        val updatedWizard = if (cur.wizard.step != WizardStep.HOME && !cur.wizard.isLocal) {
                            val currentBound = snap.activeSessions.find { it.deviceId == cur.wizard.peerDeviceId }
                            if (cur.wizard.step == WizardStep.FOLDERS) {
                                val wasBoundBefore = cur.wizard.peerDeviceId in prevSessionIds
                                val newlyArrived = snap.activeSessions.find { it.deviceId !in prevSessionIds }
                                val target = newlyArrived
                                    ?: currentBound
                                    ?: if (cur.wizard.peerDeviceId.isBlank()) {
                                        snap.activeSessions.firstOrNull()
                                    } else {
                                        null
                                    }
                                if (target != null &&
                                    (!wasBoundBefore || target.deviceId != cur.wizard.peerDeviceId)
                                ) {
                                    val samePeer = cur.wizard.peerDeviceId == target.deviceId
                                    val nextDel = when {
                                        cur.wizard.options.deletion == SyncDeletionMode.VERSIONS ->
                                            SyncDeletionMode.VERSIONS
                                        !target.hasRecycleBin() -> SyncDeletionMode.PERMANENT
                                        samePeer -> cur.wizard.options.deletion
                                        else -> SyncDeletionMode.RECYCLE
                                    }
                                    val nextMode = normalizeModeForReadOnly(
                                        cur.wizard.options.mode,
                                        target.readOnly,
                                    )
                                    cur.wizard.copy(
                                        peerDeviceId = target.deviceId,
                                        peerDeviceName = target.deviceName,
                                        rightDir = if (samePeer) cur.wizard.rightDir else "",
                                        options = cur.wizard.options.copy(
                                            mode = nextMode,
                                            deletion = nextDel,
                                        ),
                                    )
                                } else if (currentBound?.readOnly == true) {
                                    val nextMode = normalizeModeForReadOnly(
                                        cur.wizard.options.mode,
                                        true,
                                    )
                                    if (nextMode != cur.wizard.options.mode) {
                                        cur.wizard.copy(
                                            options = cur.wizard.options.copy(mode = nextMode),
                                        )
                                    } else {
                                        cur.wizard
                                    }
                                } else {
                                    cur.wizard
                                }
                            } else if (cur.wizard.step in setOf(WizardStep.RULES, WizardStep.PREVIEW) &&
                                cur.wizard.peerDeviceId.isNotBlank() &&
                                currentBound == null &&
                                (cur.wizard.preview != null || cur.wizard.previewLoading)
                            ) {
                                didInvalidatePreview = true
                                shouldClearNativePreview = true
                                cur.wizard.copy(
                                    preview = null,
                                    previewLoading = false,
                                    previewMutating = false,
                                    previewItems = emptyList(),
                                    previewTotalMatched = 0,
                                    previewHasMore = false,
                                    previewLoadingMore = false,
                                )
                            } else if (currentBound?.readOnly == true) {
                                val nextMode = normalizeModeForReadOnly(cur.wizard.options.mode, true)
                                if (cur.wizard.step == WizardStep.RULES) {
                                    if (nextMode != cur.wizard.options.mode) {
                                        cur.wizard.copy(
                                            options = cur.wizard.options.copy(mode = nextMode),
                                        )
                                    } else {
                                        cur.wizard
                                    }
                                } else if (cur.wizard.step == WizardStep.PREVIEW) {
                                    val staleRemoteWritePreview =
                                        cur.wizard.preview?.hasRemoteWrite() == true ||
                                            (cur.wizard.previewLoading && nextMode != cur.wizard.options.mode)
                                    if (staleRemoteWritePreview) {
                                        didInvalidatePreview = true
                                        shouldClearNativePreview = true
                                        wizardReadOnlyNotice = "对方设备已切换为只读模式，请重新对比"
                                        cur.wizard.copy(
                                            step = WizardStep.RULES,
                                            options = cur.wizard.options.copy(mode = nextMode),
                                            preview = null,
                                            previewLoading = false,
                                            previewMutating = false,
                                            previewItems = emptyList(),
                                            previewTotalMatched = 0,
                                            previewHasMore = false,
                                            previewLoadingMore = false,
                                        )
                                    } else if (nextMode != cur.wizard.options.mode) {
                                        cur.wizard.copy(
                                            options = cur.wizard.options.copy(mode = nextMode),
                                        )
                                    } else {
                                        cur.wizard
                                    }
                                } else {
                                    cur.wizard
                                }
                            } else {
                                cur.wizard
                            }
                        } else {
                            cur.wizard
                        }
                        cur.copy(
                            snapshot = snap,
                            selectedSessionId = chosenId,
                            snackbarMessage = when {
                                browserDisconnected -> "与远程设备的联机已断开"
                                wizardReadOnlyNotice != null -> wizardReadOnlyNotice
                                notice != null -> notice
                                else -> cur.snackbarMessage
                            },
                            transferSubTab = adjustedSubTab,
                            sendRemoteDir = if (changedPeer) "" else cur.sendRemoteDir,
                            pullRemoteRoot = if (changedPeer) "" else cur.pullRemoteRoot,
                            pullRemoteRels = if (changedPeer) emptyList() else cur.pullRemoteRels,
                            syncRemoteDir = if (changedPeer) "" else cur.syncRemoteDir,
                            syncMode = adjustedSyncMode,
                            syncPreview = if (invalidPreview) null else cur.syncPreview,
                            syncPreviewLoading = if (invalidPreview) false else cur.syncPreviewLoading,
                            wizard = updatedWizard,
                            browser = if (browserDisconnected) null else cur.browser,
                        )
                    }
                    if (closedDisconnectedBrowser) {
                        browserLoadJob?.cancel()
                        browserReqSeq.incrementAndGet()
                    }
                    if (didInvalidatePreview) {
                        previewReqSeq.incrementAndGet()
                        previewPageReqSeq.incrementAndGet()
                    }
                    if (shouldClearNativePreview) {
                        previewJob?.cancel()
                        previewPageJob?.cancel()
                        runCatching {
                            SfsNative.nativeCancelPreview()
                            SfsNative.nativeClearCachedPreview()
                        }
                    }
                    if (jobJustCompleted) {
                        loadSavedSyncTasksInternal()
                    }
                    if (!syncForegroundService(snap, selfJob)) {
                        break
                    }
                    val fast = snap.keepScreenOn ||
                        snap.pendingIncoming != null ||
                        snap.outgoingConnect != null ||
                        _uiState.value.wizard.previewLoading
                    withTimeoutOrNull(if (fast) 200L else 800L) {
                        pollNowSignal.receive()
                    }
                } else {
                    withTimeoutOrNull(800L) {
                        pollNowSignal.receive()
                    }
                }
            }
        }
    }

    private suspend fun syncForegroundService(snap: Snapshot, selfJob: Job?): Boolean {
        val activeJob = snap.activeJob?.takeIf { it.running }
        val serving = snap.serving
        val previewLoading = _uiState.value.wizard.previewLoading
        val starting = startingTransfers.get() > 0
        val backgroundPairing = !wantForeground &&
            (snap.pendingIncoming != null || snap.outgoingConnect != null || previewLoading)
        // Include native active handoff (e.g. 2s accepting_until window after answerIncoming)
        // while excluding foreground-only sync previews so quick compares don't flash a notification.
        val nativeActiveHandoff = snap.keepScreenOn && !previewLoading
        val needService = activeJob != null ||
            serving != null ||
            starting ||
            backgroundPairing ||
            nativeActiveHandoff

        if (!needService) {
            var stopPolling = false
            nativeLifecycleMutex.withLock {
                // Guard FGS stop with active-job check under nativeLifecycleMutex so a dying
                // pollJob from onCleared() can never race headless handoff!
                if (selfJob?.isActive == false) {
                    return false
                }
                if (TransferForegroundService.isRunning()) {
                    TransferForegroundService.stop(app)
                }
                // When background transfer/serving finishes while Activity is still stopped,
                // leave peer view and release NSD/MulticastLock immediately so we neither leak
                // battery nor risk an illegal background startForegroundService later.
                if (!wantForeground) {
                    if (peerViewActive) {
                        peerViewActive = false
                        SfsNative.nativeLeavePeerView()
                        networkHelper.stop()
                    }
                    if (pollJob === selfJob) {
                        pollJob = null
                    }
                    stopPolling = true
                }
            }
            if (stopPolling) return false
            return true
        }

        val now = System.currentTimeMillis()
        if (TransferForegroundService.isRunning() && now - lastNotificationMs < 750L) {
            return true
        }
        lastNotificationMs = now

        if (activeJob != null) {
            val kindLabel = when (activeJob.kind) {
                "send" -> "正在发送文件"
                "receive" -> "正在接收文件"
                "sync" -> "正在同步文件夹"
                "local-sync" -> "正在同步本地文件夹"
                else -> "正在传输"
            }
            val pct = when {
                activeJob.bytesTotal > 0L ->
                    ((activeJob.bytesDone * 100L) / activeJob.bytesTotal).toInt().coerceIn(0, 100)
                activeJob.itemsTotal > 0L ->
                    ((activeJob.itemsDone * 100L) / activeJob.itemsTotal).toInt().coerceIn(0, 100)
                else -> TransferForegroundService.PROGRESS_INDETERMINATE
            }
            val speed = if (activeJob.speedBps > 0L) "  ${FormatUtils.formatSpeed(activeJob.speedBps)}" else ""
            val file = activeJob.currentFile.ifBlank { "${activeJob.itemsDone}/${activeJob.itemsTotal} 项" }
            TransferForegroundService.startOrUpdate(
                context = app,
                title = "$kindLabel$speed",
                subtitle = file,
                progress = pct,
            )
        } else if (serving != null) {
            val up = if (serving.sendBps > 0) "↑${FormatUtils.formatSpeed(serving.sendBps)}" else ""
            val down = if (serving.recvBps > 0) "↓${FormatUtils.formatSpeed(serving.recvBps)}" else ""
            val rate = listOf(up, down).filter { it.isNotEmpty() }.joinToString(" ")
            val subtitle = buildString {
                append(serving.currentActivity.ifBlank { "已连接" })
                if (rate.isNotEmpty()) append("  $rate")
            }
            TransferForegroundService.startOrUpdate(
                context = app,
                title = "正在与「${serving.controllerName}」联机",
                subtitle = subtitle,
                progress = -1,
            )
        }
        return true
    }

    fun selectTab(tab: MainTab) {
        _uiState.update { st ->
            val autoScope = if (tab == MainTab.TRANSFER) {
                if (st.snapshot.activeSessions.isEmpty()) TransferScope.LOCAL_SYNC else st.transferScope
            } else {
                st.transferScope
            }
            st.copy(currentTab = tab, transferScope = autoScope)
        }
    }

    fun selectTransferScope(scope: TransferScope) {
        _uiState.update { it.copy(transferScope = scope) }
    }

    fun selectTransferSubTab(sub: TransferSubTab) {
        _uiState.update { it.copy(transferSubTab = sub) }
    }

    fun selectSession(deviceId: String) {
        val changed = _uiState.value.selectedSessionId != deviceId
        if (changed) {
            cancelRunningPreview()
        }
        _uiState.update { cur ->
            if (!changed) cur
            else {
                val sess = cur.snapshot.activeSessions.find { it.deviceId == deviceId }
                val adjustedSubTab = if (sess?.readOnly == true && cur.transferSubTab == TransferSubTab.SEND) {
                    TransferSubTab.PULL
                } else {
                    cur.transferSubTab
                }
                val adjustedSyncMode = normalizeModeForReadOnly(
                    cur.syncMode,
                    sess?.readOnly == true,
                )
                cur.copy(
                    selectedSessionId = deviceId,
                    transferSubTab = adjustedSubTab,
                    syncMode = adjustedSyncMode,
                    sendRemoteDir = "",
                    pullRemoteRoot = "",
                    pullRemoteRels = emptyList(),
                    syncRemoteDir = "",
                    syncPreview = null,
                    syncPreviewLoading = false,
                )
            }
        }
    }

    fun cancelRunningPreview() {
        previewJob?.cancel()
        previewReqSeq.incrementAndGet()
        val cur = _uiState.value
        val hadPreview = cur.syncPreviewLoading || cur.syncPreview != null ||
            cur.localSyncPreviewLoading || cur.localSyncPreview != null ||
            cur.wizard.previewLoading || cur.wizard.preview != null
        if (cur.syncPreviewLoading || cur.localSyncPreviewLoading || cur.wizard.previewLoading || cur.wizard.previewMutating) {
            _uiState.update {
                it.copy(
                    syncPreviewLoading = false,
                    localSyncPreviewLoading = false,
                    wizard = it.wizard.copy(
                        previewLoading = false,
                        previewMutating = false,
                    ),
                )
            }
        }
        if (hadPreview) {
            // nativeCancelPreview() clears cached_preview atomically in Rust; track the cancel job
            // so a rapid subsequent preview joins it first instead of racing!
            previewCancelJob = viewModelScope.launch(Dispatchers.IO) {
                runCatching { SfsNative.nativeCancelPreview() }
                triggerPollNow()
            }
        }
    }

    private fun normalizeModeForReadOnly(mode: SyncMode, readOnly: Boolean): SyncMode {
        if (!readOnly) return mode
        return when (mode) {
            SyncMode.TWO_WAY -> SyncMode.UPDATE_DOWNLOAD
            SyncMode.MIRROR_UPLOAD -> SyncMode.MIRROR_DOWNLOAD
            SyncMode.UPDATE_UPLOAD -> SyncMode.UPDATE_DOWNLOAD
            SyncMode.MIRROR_DOWNLOAD, SyncMode.UPDATE_DOWNLOAD -> mode
        }
    }

    fun startSyncWizardWithPeer(deviceId: String) {
        selectSession(deviceId)
        val sess = _uiState.value.snapshot.activeSessions.find { it.deviceId == deviceId }
        cancelRunningPreview()
        _uiState.update {
            it.copy(
                currentTab = MainTab.TRANSFER,
                transferScope = TransferScope.LOCAL_SYNC,
                wizard = SyncWizardState(
                    step = WizardStep.FOLDERS,
                    isLocal = false,
                    peerDeviceId = deviceId,
                    peerDeviceName = sess?.deviceName.orEmpty(),
                    options = SyncOptionsConfig(
                        mode = normalizeModeForReadOnly(SyncMode.TWO_WAY, sess?.readOnly == true),
                        deletion = if (sess?.hasRecycleBin() == true) {
                            SyncDeletionMode.RECYCLE
                        } else {
                            SyncDeletionMode.PERMANENT
                        },
                    ),
                ),
            )
        }
    }

    fun showMessage(msg: String) {
        _uiState.update { it.copy(snackbarMessage = msg) }
    }

    fun consumeSnackbar() {
        _uiState.update { it.copy(snackbarMessage = null) }
    }

    fun clearBannerError() {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeClearError()
            triggerPollNow()
        }
    }

    // --- Connection & Pairing Actions ---

    fun connectDiscovered(deviceId: String) {
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeParser.parseUnit(SfsNative.nativeConnectDiscovered(deviceId))
            triggerPollNow()
            if (!res.ok) showMessage(res.error ?: "连接失败")
        }
    }

    fun connectTrusted(deviceId: String) {
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeParser.parseUnit(SfsNative.nativeConnectTrusted(deviceId))
            triggerPollNow()
            if (res.ok) {
                _uiState.update {
                    if (it.wizard.step == WizardStep.HOME) it.copy(currentTab = MainTab.CONNECT)
                    else it
                }
            } else {
                showMessage(res.error ?: "无法直连该设备")
            }
        }
    }

    fun connectManual(addr: String) {
        val trimmed = addr.trim()
        if (trimmed.isEmpty()) {
            showMessage("请输入对方的局域网 IP 地址")
            return
        }
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeParser.parseUnit(SfsNative.nativeConnectManual(trimmed))
            triggerPollNow()
            if (!res.ok) showMessage(res.error ?: "连接失败")
        }
    }

    fun cancelOutgoing() {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeCancelOutgoing()
            triggerPollNow()
        }
    }

    fun answerIncoming(accepted: Boolean, rememberTrust: Boolean, readOnly: Boolean) {
        if (accepted) {
            startingTransfers.incrementAndGet()
            if (wantForeground) {
                TransferForegroundService.clearTimeoutOnUserAction()
                if (!TransferForegroundService.isRunning()) {
                    TransferForegroundService.startOrUpdate(
                        context = app,
                        title = "ShadowFileSync 保持联机中",
                        subtitle = "正在建立联机被控会话",
                        progress = TransferForegroundService.PROGRESS_INDETERMINATE,
                    )
                }
            }
        }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                SfsNative.nativeAnswerIncoming(accepted, rememberTrust, readOnly)
                triggerPollNow()
            } finally {
                if (accepted) {
                    startingTransfers.decrementAndGet()
                }
            }
        }
    }

    fun disconnectServing() {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeDisconnectServing()
            triggerPollNow()
        }
    }

    fun disconnectController(deviceId: String) {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeDisconnectController(deviceId)
            triggerPollNow()
        }
    }

    fun refreshNetwork() {
        viewModelScope.launch(Dispatchers.IO) {
            networkHelper.refreshInterfaces()
            networkHelper.restartDiscovery()
            triggerPollNow()
            showMessage("已刷新网络与附近设备")
        }
    }

    // --- Settings Actions ---

    fun setDeviceName(name: String) {
        val trimmed = name.trim()
        if (trimmed.isEmpty()) return
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeSetDeviceName(trimmed)
            triggerPollNow()
            showMessage("设备名称已更新为「$trimmed」")
        }
    }

    fun setReadOnly(readOnly: Boolean) {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeSetReadOnly(readOnly)
            triggerPollNow()
        }
    }

    fun setAutoAcceptTrusted(autoAccept: Boolean) {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeSetAutoAcceptTrusted(autoAccept)
            triggerPollNow()
        }
    }

    fun setBufferMib(mib: Int) {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeSetBufferMib(mib)
            triggerPollNow()
        }
    }

    fun setAccessScope(restricted: Boolean, roots: List<String>) {
        viewModelScope.launch(Dispatchers.IO) {
            val arr = JSONArray()
            roots.forEach { arr.put(it) }
            SfsNative.nativeSetAccessScope(restricted, arr.toString())
            triggerPollNow()
        }
    }

    fun removeRestrictedRoot(path: String) {
        val snap = _uiState.value.snapshot
        val updated = snap.restrictedRoots.filter { it != path }
        setAccessScope(snap.restricted, updated)
    }

    fun forgetTrusted(deviceId: String) {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeForgetTrusted(deviceId)
            triggerPollNow()
            showMessage("已移除设备信任")
        }
    }

    fun removeAndDisconnectPeer(deviceId: String) {
        viewModelScope.launch(Dispatchers.IO) {
            runCatching { SfsNative.nativeDisconnectController(deviceId) }
            runCatching { SfsNative.nativeForgetTrusted(deviceId) }
            triggerPollNow()
            showMessage("已断开连接并移除设备信任")
        }
    }

    fun repairConnectedPeer(session: ActiveSession) {
        viewModelScope.launch(Dispatchers.IO) {
            val snap = _uiState.value.snapshot
            val liveEndpoint = session.remoteEndpoint.trim()
            val trustedAddr = snap.trustedPeers
                .find { it.deviceId == session.deviceId }
                ?.lastAddr
                ?.trim()
                .orEmpty()
            val discoveredAddr = snap.discoveredPeers
                .find { it.deviceId == session.deviceId }
                ?.addr
                ?.trim()
                .orEmpty()
            runCatching { SfsNative.nativeDisconnectController(session.deviceId) }
            runCatching { SfsNative.nativeForgetTrusted(session.deviceId) }
            triggerPollNow()
            kotlinx.coroutines.delay(200L)
            val target = liveEndpoint
                .ifEmpty { trustedAddr }
                .ifEmpty { discoveredAddr }
                .ifEmpty { session.remoteAddr.trim() }
            if (target.isNotEmpty()) {
                val res = NativeParser.parseUnit(SfsNative.nativeConnectManual(target))
                if (!res.ok) {
                    showMessage(res.error ?: "重新配对发起失败，请手动重连")
                } else {
                    showMessage("正在发起重新配对…")
                }
            } else {
                showMessage("已移除旧信任，请在附近设备中重新连接")
            }
            triggerPollNow()
        }
    }

    // --- Quick Transfer & Sync Actions ---

    fun setSendOverwrite(overwrite: Boolean) {
        _uiState.update { it.copy(sendOverwrite = overwrite) }
    }

    fun removeSendLocalPath(path: String) {
        _uiState.update { it.copy(sendLocalPaths = it.sendLocalPaths.filter { p -> p != path }) }
    }

    fun clearSendLocalPaths() {
        _uiState.update { it.copy(sendLocalPaths = emptyList()) }
    }

    fun removePullRemoteRel(rel: String) {
        _uiState.update { it.copy(pullRemoteRels = it.pullRemoteRels.filter { r -> r != rel }) }
    }

    fun clearPullRemoteItems() {
        _uiState.update { it.copy(pullRemoteRels = emptyList()) }
    }

    fun startSendFiles() {
        val st = _uiState.value
        val devId = st.selectedSessionId ?: return showMessage("请先连接一台远程设备")
        if (st.sendLocalPaths.isEmpty()) return showMessage("请先选择要发送的本地文件或文件夹")
        if (st.sendRemoteDir.isBlank()) return showMessage("请先选择对方接收目录")

        // Start FGS synchronously on the main thread BEFORE dispatching JNI work so rapid
        // tap-then-lock-screen never misses WakeLock/WifiLock or hits Android 12+ background FGS restriction!
        startingTransfers.incrementAndGet()
        if (wantForeground) {
            TransferForegroundService.clearTimeoutOnUserAction()
            if (!TransferForegroundService.isRunning()) {
                TransferForegroundService.startOrUpdate(
                    context = app,
                    title = "正在发送文件",
                    subtitle = "正在准备发送…",
                    progress = TransferForegroundService.PROGRESS_INDETERMINATE,
                )
            }
        }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                val arr = JSONArray().apply { st.sendLocalPaths.forEach { put(it) } }
                val res = NativeParser.parseLong(
                    SfsNative.nativeStartSendPaths(devId, arr.toString(), st.sendRemoteDir, st.sendOverwrite),
                )
                if (!res.ok) {
                    showMessage(res.error ?: "启动发送失败")
                }
            } finally {
                startingTransfers.decrementAndGet()
                triggerPollNow()
            }
        }
    }

    fun startPullFiles() {
        val st = _uiState.value
        val devId = st.selectedSessionId ?: return showMessage("请先连接一台远程设备")
        if (st.pullRemoteRoot.isBlank() || st.pullRemoteRels.isEmpty()) {
            return showMessage("请先从对方设备选择要接收的文件或文件夹")
        }
        val localDir = st.pullLocalDir.ifBlank { defaultDownloadDir() }

        startingTransfers.incrementAndGet()
        if (wantForeground) {
            TransferForegroundService.clearTimeoutOnUserAction()
            if (!TransferForegroundService.isRunning()) {
                TransferForegroundService.startOrUpdate(
                    context = app,
                    title = "正在接收文件",
                    subtitle = "正在准备接收…",
                    progress = TransferForegroundService.PROGRESS_INDETERMINATE,
                )
            }
        }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                File(localDir).mkdirs()
                val arr = JSONArray().apply { st.pullRemoteRels.forEach { put(it) } }
                val res = NativeParser.parseLong(
                    SfsNative.nativeStartReceivePaths(devId, st.pullRemoteRoot, arr.toString(), localDir),
                )
                if (!res.ok) {
                    showMessage(res.error ?: "启动接收失败")
                }
            } finally {
                startingTransfers.decrementAndGet()
                triggerPollNow()
            }
        }
    }

    fun setSyncMode(mode: SyncMode) {
        cancelRunningPreview()
        _uiState.update { it.copy(syncMode = mode, syncPreview = null, syncPreviewLoading = false) }
    }

    fun previewDirSync() {
        val st = _uiState.value
        val devId = st.selectedSessionId ?: return showMessage("请先连接一台远程设备")
        val sess = st.snapshot.activeSessions.find { it.deviceId == devId }
        if (sess?.readOnly == true && st.syncMode in setOf(
                SyncMode.TWO_WAY,
                SyncMode.MIRROR_UPLOAD,
                SyncMode.UPDATE_UPLOAD,
            )
        ) {
            return showMessage("对方当前处于只读模式，请选择下载镜像或下载更新")
        }
        if (st.syncLocalDir.isBlank()) return showMessage("请先选择本地同步目录")
        if (st.syncRemoteDir.isBlank()) return showMessage("请先选择远程同步目录")

        val reqSeq = previewReqSeq.incrementAndGet()
        val reqLocal = st.syncLocalDir
        val reqRemote = st.syncRemoteDir
        val reqMode = st.syncMode
        previewJob?.cancel()
        val pendingCancel = previewCancelJob
        _uiState.update {
            it.copy(
                syncPreviewLoading = true,
                syncPreview = null,
                localSyncPreviewLoading = false,
                localSyncPreview = null,
            )
        }
        previewJob = viewModelScope.launch(Dispatchers.IO) {
            pendingCancel?.join()
            if (reqSeq != previewReqSeq.get()) return@launch
            triggerPollNow()
            val res = NativeParser.parseSyncPreview(
                SfsNative.nativePreviewDirSync(devId, reqLocal, reqRemote, reqMode.wire),
            )
            // Discard stale preview if user changed target peer, folders, or mode while scanning
            if (reqSeq != previewReqSeq.get()) return@launch
            val curNow = _uiState.value
            if (curNow.selectedSessionId != devId ||
                curNow.syncLocalDir != reqLocal ||
                curNow.syncRemoteDir != reqRemote ||
                curNow.syncMode != reqMode
            ) {
                return@launch
            }
            _uiState.update { cur ->
                cur.copy(
                    syncPreviewLoading = false,
                    syncPreview = res.data,
                )
            }
            if (!res.ok) {
                showMessage(res.error ?: "目录对比失败")
            } else if (res.data?.items?.isEmpty() == true) {
                if (res.data.skippedCount > 0L) {
                    showMessage("除跳过的 ${res.data.skippedCount} 项无权限/不可读项目外，其余目录一致")
                } else {
                    showMessage("两侧目录完全一致，无需同步")
                }
            }
        }
    }

    fun executeDirSync() {
        val st = _uiState.value
        val devId = st.selectedSessionId ?: return showMessage("请先连接一台远程设备")
        val preview = st.syncPreview ?: return showMessage("请先执行对比预览")
        if (preview.totalItems == 0) return showMessage("没有需要执行的变更")

        startingTransfers.incrementAndGet()
        if (wantForeground) {
            TransferForegroundService.clearTimeoutOnUserAction()
            if (!TransferForegroundService.isRunning()) {
                TransferForegroundService.startOrUpdate(
                    context = app,
                    title = "正在同步文件夹",
                    subtitle = "正在准备同步…",
                    progress = TransferForegroundService.PROGRESS_INDETERMINATE,
                )
            }
        }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                val res = NativeParser.parseLong(
                    SfsNative.nativeStartExecuteDirSync(devId, preview.previewId),
                )
                if (res.ok) {
                    _uiState.update { it.copy(syncPreview = null) }
                } else {
                    showMessage(res.error ?: "启动同步失败")
                }
            } finally {
                startingTransfers.decrementAndGet()
                triggerPollNow()
            }
        }
    }

    // --- Offline Local-to-Local Folder Sync ---

    fun setLocalSyncMode(mode: SyncMode) {
        cancelRunningPreview()
        _uiState.update {
            it.copy(
                localSyncMode = mode,
                localSyncPreview = null,
                localSyncPreviewLoading = false,
            )
        }
    }

    fun swapLocalSyncDirs() {
        cancelRunningPreview()
        _uiState.update { cur ->
            cur.copy(
                localSyncLeftDir = cur.localSyncRightDir,
                localSyncRightDir = cur.localSyncLeftDir,
                localSyncPreview = null,
                localSyncPreviewLoading = false,
            )
        }
    }

    fun previewLocalDirSync() {
        val st = _uiState.value
        if (!st.hasAllFilesAccess) return showMessage("请先授予所有文件访问权限")
        if (st.localSyncLeftDir.isBlank()) return showMessage("请先选择左侧文件夹")
        if (st.localSyncRightDir.isBlank()) return showMessage("请先选择右侧文件夹")

        val reqSeq = previewReqSeq.incrementAndGet()
        val reqLeft = st.localSyncLeftDir
        val reqRight = st.localSyncRightDir
        val reqMode = st.localSyncMode
        previewJob?.cancel()
        val pendingCancel = previewCancelJob
        _uiState.update {
            it.copy(
                localSyncPreviewLoading = true,
                localSyncPreview = null,
                syncPreviewLoading = false,
                syncPreview = null,
            )
        }
        previewJob = viewModelScope.launch(Dispatchers.IO) {
            pendingCancel?.join()
            if (reqSeq != previewReqSeq.get()) return@launch
            triggerPollNow()
            val res = NativeParser.parseSyncPreview(
                SfsNative.nativePreviewLocalDirSync(reqLeft, reqRight, reqMode.wire),
            )
            if (reqSeq != previewReqSeq.get()) return@launch
            val curNow = _uiState.value
            if (curNow.localSyncLeftDir != reqLeft ||
                curNow.localSyncRightDir != reqRight ||
                curNow.localSyncMode != reqMode
            ) {
                return@launch
            }
            _uiState.update { cur ->
                cur.copy(
                    localSyncPreviewLoading = false,
                    localSyncPreview = res.data,
                )
            }
            if (!res.ok) {
                showMessage(res.error ?: "对比失败")
            } else if (res.data?.items?.isEmpty() == true) {
                if (res.data.skippedCount > 0L) {
                    showMessage("除跳过的 ${res.data.skippedCount} 项不可读项目外，两个文件夹内容一致")
                } else {
                    showMessage("两个文件夹内容完全一致，无需同步")
                }
            }
        }
    }

    fun executeLocalDirSync() {
        val st = _uiState.value
        val preview = st.localSyncPreview ?: return showMessage("请先对比查看差异")
        if (preview.totalItems == 0) return showMessage("没有需要同步的变更")

        startingTransfers.incrementAndGet()
        if (wantForeground) {
            TransferForegroundService.clearTimeoutOnUserAction()
            if (!TransferForegroundService.isRunning()) {
                TransferForegroundService.startOrUpdate(
                    context = app,
                    title = "正在同步本地文件夹",
                    subtitle = "正在准备同步…",
                    progress = TransferForegroundService.PROGRESS_INDETERMINATE,
                )
            }
        }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                val res = NativeParser.parseLong(
                    SfsNative.nativeStartExecuteLocalDirSync(preview.previewId),
                )
                if (res.ok) {
                    _uiState.update { it.copy(localSyncPreview = null) }
                } else {
                    showMessage(res.error ?: "启动本地同步失败")
                }
            } finally {
                startingTransfers.decrementAndGet()
                triggerPollNow()
            }
        }
    }

    // --- Guided Desktop-Parity Sync Wizard & Saved Tasks ---

    private fun loadSavedSyncTasksInternal() {
        val res = NativeParser.parseSyncTasks(SfsNative.nativeListSyncTasks())
        if (res.ok && res.data != null) {
            _uiState.update { it.copy(savedTasks = res.data) }
        }
    }

    fun refreshSavedSyncTasks() {
        viewModelScope.launch(Dispatchers.IO) { loadSavedSyncTasksInternal() }
    }

    fun startNewSyncWizard() {
        cancelRunningPreview()
        _uiState.update { cur ->
            cur.copy(
                transferScope = TransferScope.LOCAL_SYNC,
                wizard = SyncWizardState(step = WizardStep.FOLDERS, isLocal = true),
            )
        }
    }

    fun closeSyncWizard() {
        cancelRunningPreview()
        _uiState.update { it.copy(wizard = SyncWizardState(step = WizardStep.HOME)) }
    }

    fun setWizardStep(step: WizardStep) {
        if (step != WizardStep.PREVIEW) {
            cancelRunningPreview()
        }
        _uiState.update { cur ->
            cur.copy(
                wizard = cur.wizard.copy(
                    step = step,
                    preview = if (step == WizardStep.PREVIEW) cur.wizard.preview else null,
                    previewLoading = if (step == WizardStep.PREVIEW) cur.wizard.previewLoading else false,
                    previewMutating = if (step == WizardStep.PREVIEW) cur.wizard.previewMutating else false,
                ),
            )
        }
    }

    fun setWizardTargetLocal(isLocal: Boolean) {
        cancelRunningPreview()
        _uiState.update { cur ->
            val firstPeer = cur.snapshot.activeSessions.firstOrNull()
            val peerId = if (isLocal) "" else cur.wizard.peerDeviceId.ifBlank { firstPeer?.deviceId.orEmpty() }
            val peerSess = if (isLocal) null else {
                cur.snapshot.activeSessions.find { it.deviceId == peerId } ?: firstPeer
            }
            val resolvedPeerId = if (isLocal) "" else (peerSess?.deviceId ?: peerId)
            val peerName = peerSess?.deviceName.orEmpty()
            val nextMode = if (isLocal) {
                cur.wizard.options.mode
            } else {
                normalizeModeForReadOnly(cur.wizard.options.mode, peerSess?.readOnly == true)
            }
            val nextDeletion = when {
                isLocal || peerSess?.hasRecycleBin() != true -> {
                    if (cur.wizard.options.deletion == SyncDeletionMode.RECYCLE) {
                        SyncDeletionMode.PERMANENT
                    } else {
                        cur.wizard.options.deletion
                    }
                }
                cur.wizard.options.deletion == SyncDeletionMode.PERMANENT -> SyncDeletionMode.RECYCLE
                else -> cur.wizard.options.deletion
            }
            cur.copy(
                wizard = cur.wizard.copy(
                    isLocal = isLocal,
                    peerDeviceId = resolvedPeerId,
                    peerDeviceName = peerName,
                    rightDir = "",
                    options = cur.wizard.options.copy(
                        mode = nextMode,
                        deletion = nextDeletion,
                    ),
                    preview = null,
                    previewLoading = false,
                ),
            )
        }
    }

    fun setWizardPeer(deviceId: String) {
        cancelRunningPreview()
        _uiState.update { cur ->
            val sess = cur.snapshot.activeSessions.find { it.deviceId == deviceId }
            val adjustedMode = normalizeModeForReadOnly(
                cur.wizard.options.mode,
                sess?.readOnly == true,
            )
            val nextDeletion = when {
                sess?.hasRecycleBin() != true && cur.wizard.options.deletion == SyncDeletionMode.RECYCLE ->
                    SyncDeletionMode.PERMANENT
                sess?.hasRecycleBin() == true && cur.wizard.options.deletion == SyncDeletionMode.PERMANENT ->
                    SyncDeletionMode.RECYCLE
                else -> cur.wizard.options.deletion
            }
            cur.copy(
                wizard = cur.wizard.copy(
                    isLocal = false,
                    peerDeviceId = deviceId,
                    peerDeviceName = sess?.deviceName.orEmpty(),
                    rightDir = "",
                    options = cur.wizard.options.copy(
                        mode = adjustedMode,
                        deletion = nextDeletion,
                    ),
                    preview = null,
                    previewLoading = false,
                ),
            )
        }
    }

    fun swapWizardLocalDirs() {
        val w = _uiState.value.wizard
        if (!w.isLocal) return
        cancelRunningPreview()
        _uiState.update { cur ->
            cur.copy(
                wizard = cur.wizard.copy(
                    leftDir = cur.wizard.rightDir,
                    rightDir = cur.wizard.leftDir,
                    preview = null,
                    previewLoading = false,
                ),
            )
        }
    }

    fun updateWizardOptions(transform: (SyncOptionsConfig) -> SyncOptionsConfig) {
        cancelRunningPreview()
        _uiState.update { cur ->
            cur.copy(
                wizard = cur.wizard.copy(
                    options = transform(cur.wizard.options),
                    preview = null,
                    previewLoading = false,
                ),
            )
        }
    }

    fun openSavedTask(task: SavedSyncTask, runCompareImmediately: Boolean) {
        cancelRunningPreview()
        if (runCompareImmediately && !_uiState.value.hasAllFilesAccess) {
            showMessage("请先授予所有文件访问权限")
            return
        }
        if (!task.isLocal) {
            val connected = _uiState.value.snapshot.activeSessions.any { it.deviceId == task.peerDeviceId }
            if (!connected && runCompareImmediately) {
                showMessage("请先在「联机」页连接「${task.peerDeviceName.ifBlank { "目标设备" }}」")
                return
            }
        }
        val livePeer = if (task.isLocal) null else {
            _uiState.value.snapshot.activeSessions.find { it.deviceId == task.peerDeviceId }
        }
        val livePeerName = livePeer?.deviceName ?: task.peerDeviceName
        val normalizedMode = if (!task.isLocal && livePeer?.readOnly == true) {
            normalizeModeForReadOnly(task.options.mode, true)
        } else {
            task.options.mode
        }
        val modeAdjustedForReadOnly = normalizedMode != task.options.mode
        val safeDeletion = if ((task.isLocal || livePeer?.hasRecycleBin() == false) &&
            task.options.deletion == SyncDeletionMode.RECYCLE
        ) {
            SyncDeletionMode.PERMANENT
        } else {
            task.options.deletion
        }
        val safeOptions = task.options.copy(
            mode = normalizedMode,
            deletion = safeDeletion,
        )
        _uiState.update { cur ->
            cur.copy(
                transferScope = TransferScope.LOCAL_SYNC,
                wizard = SyncWizardState(
                    // Stay on RULES when `runCompareImmediately` is true so `previewWizardSync()`
                    // only advances to PREVIEW after all preconditions (e.g. read-only check) pass!
                    step = if (runCompareImmediately) WizardStep.RULES else WizardStep.FOLDERS,
                    taskId = task.id,
                    taskName = task.name,
                    isLocal = task.isLocal,
                    peerDeviceId = task.peerDeviceId,
                    peerDeviceName = livePeerName,
                    leftDir = task.leftDir,
                    rightDir = task.rightDir,
                    options = safeOptions,
                ),
            )
        }
        if (runCompareImmediately) {
            if (modeAdjustedForReadOnly) {
                showMessage("对方已开启只读模式，已切换为「${normalizedMode.label}」，请确认后开始对比")
            } else {
                previewWizardSync()
            }
        }
    }

    fun previewWizardSync() {
        val st = _uiState.value
        val w = st.wizard
        if (!st.hasAllFilesAccess) return showMessage("请先授予所有文件访问权限")
        if (w.leftDir.isBlank() || w.rightDir.isBlank()) return showMessage("请先选择左右两侧文件夹")
        if (!w.isLocal) {
            val sess = st.snapshot.activeSessions.find { it.deviceId == w.peerDeviceId }
                ?: return showMessage("目标设备尚未连接，请先在「联机」页连接")
            if (sess.readOnly && w.options.mode in setOf(
                    SyncMode.TWO_WAY,
                    SyncMode.MIRROR_UPLOAD,
                    SyncMode.UPDATE_UPLOAD,
                )
            ) {
                return showMessage("对方已开启只读模式，请选择镜像到手机或更新到手机")
            }
        }

        val reqSeq = previewReqSeq.incrementAndGet()
        val devId = if (w.isLocal) "" else w.peerDeviceId
        val reqLeft = w.leftDir
        val reqRight = w.rightDir
        val reqOpts = w.options
        previewJob?.cancel()
        val pendingCancel = previewCancelJob
        _uiState.update { cur ->
            cur.copy(
                wizard = cur.wizard.copy(
                    step = WizardStep.PREVIEW,
                    previewLoading = true,
                    previewMutating = false,
                    startingSync = false,
                    preview = null,
                    previewFilter = "diff",
                    previewSearch = "",
                    previewItems = emptyList(),
                    previewTotalMatched = 0,
                    previewHasMore = false,
                    previewLoadingMore = false,
                    runningJobId = 0L,
                ),
            )
        }
        previewJob = viewModelScope.launch(Dispatchers.IO) {
            pendingCancel?.join()
            if (reqSeq != previewReqSeq.get()) return@launch
            triggerPollNow()
            val res = NativeParser.parseSyncPreview(
                SfsNative.nativePreviewSyncWithOptions(
                    devId,
                    reqLeft,
                    reqRight,
                    reqOpts.toJson().toString(),
                ),
            )
            if (reqSeq != previewReqSeq.get()) return@launch
            val data = res.data
            _uiState.update { cur ->
                cur.copy(
                    wizard = cur.wizard.copy(
                        previewLoading = false,
                        preview = data,
                        previewItems = data?.items.orEmpty(),
                        previewTotalMatched = data?.totalItems ?: 0,
                        previewHasMore = data?.truncated == true,
                        previewLoadingMore = false,
                    ),
                )
            }
            if (!res.ok) {
                showMessage(res.error ?: "对比失败")
            }
        }
    }

    fun setWizardPreviewFilter(filter: String) {
        val w = _uiState.value.wizard
        if (w.previewFilter == filter) return
        _uiState.update {
            it.copy(
                wizard = it.wizard.copy(
                    previewFilter = filter,
                    previewHasMore = false,
                    previewLoadingMore = true,
                ),
            )
        }
        queryWizardPreviewPage(reset = true)
    }

    fun setWizardPreviewSearch(query: String) {
        val w = _uiState.value.wizard
        if (w.previewSearch == query) return
        _uiState.update {
            it.copy(
                wizard = it.wizard.copy(
                    previewSearch = query,
                    previewHasMore = false,
                    previewLoadingMore = true,
                ),
            )
        }
        queryWizardPreviewPage(
            reset = true,
            debounceMs = if (query.isNotEmpty()) 160L else 0L,
        )
    }

    fun loadMoreWizardPreviewItems() {
        val w = _uiState.value.wizard
        if (w.preview == null || !w.previewHasMore || w.previewLoadingMore || w.previewMutating) return
        queryWizardPreviewPage(reset = false)
    }

    private fun beginPreviewMutation(previewId: Long) {
        synchronized(previewMutationLock) {
            if (mutatingPreviewId != previewId) {
                mutatingPreviewId = previewId
                mutatingPreviewCount = 0
            }
            mutatingPreviewCount += 1
        }
        _uiState.update { cur ->
            if (cur.wizard.preview?.previewId != previewId) cur
            else cur.copy(
                wizard = cur.wizard.copy(
                    previewMutating = true,
                    previewLoadingMore = true,
                ),
            )
        }
    }

    private fun endPreviewMutation(previewId: Long) {
        val stillMutating = synchronized(previewMutationLock) {
            if (mutatingPreviewId == previewId) {
                mutatingPreviewCount = (mutatingPreviewCount - 1).coerceAtLeast(0)
                mutatingPreviewCount > 0
            } else {
                false
            }
        }
        _uiState.update { cur ->
            if (cur.wizard.preview?.previewId == previewId) {
                cur.copy(wizard = cur.wizard.copy(previewMutating = stillMutating))
            } else if (cur.wizard.preview == null && cur.wizard.previewMutating) {
                cur.copy(wizard = cur.wizard.copy(previewMutating = false))
            } else {
                cur
            }
        }
    }

    private fun queryWizardPreviewPage(
        reset: Boolean,
        keepCount: Int? = null,
        debounceMs: Long = 0L,
    ) {
        val w = _uiState.value.wizard
        val previewId = w.preview?.previewId ?: return
        val filter = w.previewFilter
        val search = w.previewSearch
        val offset = if (reset) 0 else w.previewItems.size
        val limit = keepCount?.coerceIn(150, 500) ?: 150
        val seq = previewPageReqSeq.incrementAndGet()
        if (reset) {
            previewPageJob?.cancel()
        } else {
            _uiState.update { it.copy(wizard = it.wizard.copy(previewLoadingMore = true)) }
        }
        previewPageJob = viewModelScope.launch(Dispatchers.IO) {
            if (debounceMs > 0L) {
                delay(debounceMs)
            }
            if (seq != previewPageReqSeq.get()) return@launch
            val res = previewMutationMutex.withLock {
                if (seq != previewPageReqSeq.get()) return@withLock null
                NativeParser.parsePreviewPage(
                    SfsNative.nativeQueryPreviewPage(previewId, filter, search, offset, limit),
                )
            } ?: return@launch
            if (seq != previewPageReqSeq.get()) return@launch
            if (res.ok && res.data != null) {
                val page = res.data
                _uiState.update { cur ->
                    if (cur.wizard.preview?.previewId != previewId) return@update cur
                    val merged = if (reset) {
                        page.items
                    } else {
                        (cur.wizard.previewItems + page.items).distinctBy { it.action to it.relPath }
                    }
                    cur.copy(
                        wizard = cur.wizard.copy(
                            previewItems = merged,
                            previewTotalMatched = page.totalMatched,
                            previewHasMore = page.hasMore,
                            previewLoadingMore = false,
                        ),
                    )
                }
            } else {
                var stillCurrent = false
                _uiState.update { cur ->
                    if (cur.wizard.preview?.previewId != previewId) {
                        stillCurrent = false
                        return@update cur
                    }
                    stillCurrent = true
                    cur.copy(
                        wizard = cur.wizard.copy(
                            previewHasMore = false,
                            previewLoadingMore = false,
                        ),
                    )
                }
                val err = res.error
                if (stillCurrent && !err.isNullOrBlank()) {
                    showMessage(err)
                }
            }
        }
    }

    private fun applyOverridesLocked(
        targetPreviewId: Long,
        overrides: Map<String, String>,
    ) {
        val currentWizard = _uiState.value.wizard
        if (currentWizard.preview?.previewId != targetPreviewId || overrides.isEmpty()) {
            _uiState.update { cur ->
                if (cur.wizard.preview?.previewId == targetPreviewId && cur.wizard.previewLoadingMore) {
                    cur.copy(wizard = cur.wizard.copy(previewLoadingMore = false))
                } else {
                    cur
                }
            }
            return
        }
        val keepCount = currentWizard.previewItems.size.coerceAtLeast(150)
        val obj = JSONObject()
        overrides.forEach { (k, v) -> obj.put(k, v) }
        val res = NativeParser.parseSyncPreview(
            SfsNative.nativeUpdatePreviewOverrides(targetPreviewId, obj.toString()),
        )
        if (!res.ok || res.data == null) {
            _uiState.update { cur ->
                if (cur.wizard.preview?.previewId != targetPreviewId) cur
                else cur.copy(wizard = cur.wizard.copy(previewLoadingMore = false))
            }
            showMessage(res.error ?: "更新操作失败")
            return
        }
        val updatedPrev = res.data
        // Immediately publish updated summary counts before re-querying the visible page.
        _uiState.update { cur ->
            if (cur.wizard.preview?.previewId != targetPreviewId) return@update cur
            cur.copy(wizard = cur.wizard.copy(preview = updatedPrev))
        }
        // Re-query the visible items using the LATEST filter/search AFTER native overrides
        // are applied, cancelling any pre-override page query so stale items can never overwrite.
        val seq = previewPageReqSeq.incrementAndGet()
        previewPageJob?.cancel()
        val curW = _uiState.value.wizard
        if (curW.preview?.previewId != targetPreviewId) return
        val filter = curW.previewFilter
        val search = curW.previewSearch
        val collected = ArrayList<SyncActionItem>(keepCount.coerceAtMost(2000))
        var offset = 0
        var totalMatched = updatedPrev.totalItems
        var hasMore = updatedPrev.truncated
        var pageFailed = false
        var pageError: String? = null
        while (collected.size < keepCount) {
            if (seq != previewPageReqSeq.get()) return
            val want = (keepCount - collected.size).coerceAtMost(500)
            val pageRes = NativeParser.parsePreviewPage(
                SfsNative.nativeQueryPreviewPage(
                    targetPreviewId,
                    filter,
                    search,
                    offset,
                    want,
                ),
            )
            val page = pageRes.data
            if (!pageRes.ok || page == null) {
                hasMore = false
                pageFailed = true
                pageError = pageRes.error
                break
            }
            totalMatched = page.totalMatched
            hasMore = page.hasMore
            collected.addAll(page.items)
            offset += page.items.size
            if (!page.hasMore || page.items.isEmpty()) break
        }
        if (seq != previewPageReqSeq.get()) return
        val previewExpired = pageFailed && (
            pageError?.contains("过期") == true ||
                pageError?.contains("expired", ignoreCase = true) == true
            )
        var stillCurrent = false
        _uiState.update { cur ->
            if (cur.wizard.preview?.previewId != targetPreviewId) {
                stillCurrent = false
                return@update cur
            }
            stillCurrent = true
            if (pageFailed && collected.isEmpty() && !previewExpired) {
                cur.copy(
                    wizard = cur.wizard.copy(
                        previewHasMore = false,
                        previewLoadingMore = false,
                    ),
                )
            } else {
                cur.copy(
                    wizard = cur.wizard.copy(
                        previewItems = collected.distinctBy { it.action to it.relPath },
                        previewTotalMatched = if (previewExpired && collected.isEmpty()) 0 else totalMatched,
                        previewHasMore = hasMore,
                        previewLoadingMore = false,
                    ),
                )
            }
        }
        val err = pageError
        if (stillCurrent && !err.isNullOrBlank()) {
            showMessage(err)
        }
    }

    fun overrideWizardPreviewItems(
        overrides: Map<String, String>,
        expectedPreviewId: Long? = null,
    ) {
        val w = _uiState.value.wizard
        val prev = w.preview ?: return
        if (expectedPreviewId != null && prev.previewId != expectedPreviewId) return
        if (overrides.isEmpty()) return
        val targetPreviewId = prev.previewId
        beginPreviewMutation(targetPreviewId)
        viewModelScope.launch(Dispatchers.IO) {
            try {
                previewMutationMutex.withLock {
                    applyOverridesLocked(targetPreviewId, overrides)
                }
            } finally {
                endPreviewMutation(targetPreviewId)
            }
        }
    }

    fun resolveAllWizardConflicts(actionWire: String) {
        val prev = _uiState.value.wizard.preview ?: return
        val targetPreviewId = prev.previewId
        beginPreviewMutation(targetPreviewId)
        viewModelScope.launch(Dispatchers.IO) {
            try {
                previewMutationMutex.withLock {
                    if (_uiState.value.wizard.preview?.previewId != targetPreviewId) return@withLock
                    // Paginate through 100% of conflict items in native RAM (even when >500 conflicts!).
                    val map = LinkedHashMap<String, String>()
                    var offset = 0
                    while (true) {
                        if (_uiState.value.wizard.preview?.previewId != targetPreviewId) return@withLock
                        val pageRes = NativeParser.parsePreviewPage(
                            SfsNative.nativeQueryPreviewPage(targetPreviewId, "conflict", "", offset, 500),
                        )
                        val page = pageRes.data ?: break
                        for (it in page.items) {
                            val target = when (actionWire) {
                                "upload" -> when {
                                    it.isDir && it.localExists && !it.remoteExists -> "mkdir-remote"
                                    !it.isDir && it.localExists -> "upload"
                                    it.remoteExists -> "delete-remote"
                                    else -> "skip"
                                }
                                "download" -> when {
                                    it.isDir && it.remoteExists && !it.localExists -> "mkdir-local"
                                    !it.isDir && it.remoteExists -> "download"
                                    it.localExists -> "delete-local"
                                    else -> "skip"
                                }
                                else -> "skip"
                            }
                            map[it.relPath] = target
                        }
                        offset += page.items.size
                        if (!page.hasMore || page.items.isEmpty()) break
                    }
                    if (map.isNotEmpty() && _uiState.value.wizard.preview?.previewId == targetPreviewId) {
                        applyOverridesLocked(targetPreviewId, map)
                    } else {
                        _uiState.update { cur ->
                            if (cur.wizard.preview?.previewId == targetPreviewId && cur.wizard.previewLoadingMore) {
                                cur.copy(wizard = cur.wizard.copy(previewLoadingMore = false))
                            } else {
                                cur
                            }
                        }
                    }
                }
            } finally {
                endPreviewMutation(targetPreviewId)
            }
        }
    }

    fun executeWizardSync() {
        val st0 = _uiState.value
        val w0 = st0.wizard
        if (w0.startingSync || !startingWizardSync.compareAndSet(false, true)) return
        val initialPreview = w0.preview
        if (initialPreview == null) {
            startingWizardSync.set(false)
            return showMessage("请先对比差异")
        }
        if (!w0.previewMutating && initialPreview.actionableCount == 0) {
            startingWizardSync.set(false)
            return showMessage("没有需要同步的项目")
        }

        _uiState.update { cur ->
            cur.copy(wizard = cur.wizard.copy(startingSync = true))
        }
        startingTransfers.incrementAndGet()
        if (wantForeground) {
            TransferForegroundService.clearTimeoutOnUserAction()
            if (!TransferForegroundService.isRunning()) {
                TransferForegroundService.startOrUpdate(
                    context = app,
                    title = if (w0.isLocal) "正在同步本地文件夹" else "正在同步文件夹",
                    subtitle = "正在准备同步…",
                    progress = TransferForegroundService.PROGRESS_INDETERMINATE,
                )
            }
        }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                previewMutationMutex.withLock {
                    val curW = _uiState.value.wizard
                    val latestPreview = curW.preview
                    if (curW.step != WizardStep.PREVIEW || latestPreview == null) {
                        showMessage("请先对比差异")
                        return@withLock
                    }
                    if (latestPreview.actionableCount == 0) {
                        showMessage("没有需要同步的项目")
                        return@withLock
                    }
                    val res = NativeParser.parseLong(
                        SfsNative.nativeStartExecuteSync(latestPreview.previewId, curW.taskId),
                    )
                    if (res.ok && res.data != null) {
                        _uiState.update { cur ->
                            cur.copy(
                                wizard = cur.wizard.copy(
                                    step = WizardStep.RUNNING,
                                    runningJobId = res.data,
                                    preview = null,
                                    previewItems = emptyList(),
                                    previewHasMore = false,
                                    previewMutating = false,
                                    startingSync = false,
                                ),
                            )
                        }
                    } else {
                        showMessage(res.error ?: "启动同步失败")
                    }
                }
            } finally {
                startingWizardSync.set(false)
                _uiState.update { cur ->
                    if (cur.wizard.startingSync) {
                        cur.copy(wizard = cur.wizard.copy(startingSync = false))
                    } else {
                        cur
                    }
                }
                startingTransfers.decrementAndGet()
                triggerPollNow()
            }
        }
    }

    fun saveWizardAsTask(name: String) {
        val trimmed = name.trim()
        if (trimmed.isEmpty()) return showMessage("请输入任务名称")
        val w = _uiState.value.wizard
        if (w.leftDir.isBlank() || w.rightDir.isBlank()) return showMessage("请先选择左右两侧文件夹")
        val task = SavedSyncTask(
            id = w.taskId,
            name = trimmed,
            isLocal = w.isLocal,
            peerDeviceId = if (w.isLocal) "" else w.peerDeviceId,
            peerDeviceName = if (w.isLocal) "" else w.peerDeviceName,
            leftDir = w.leftDir,
            rightDir = w.rightDir,
            options = w.options,
        )
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeParser.parseSavedSyncTask(
                SfsNative.nativeSaveSyncTask(task.toJson().toString()),
            )
            if (res.ok && res.data != null) {
                loadSavedSyncTasksInternal()
                _uiState.update { cur ->
                    cur.copy(
                        wizard = cur.wizard.copy(
                            taskId = res.data.id,
                            taskName = res.data.name,
                        ),
                    )
                }
                showMessage("已保存任务「${res.data.name}」")
            } else {
                showMessage(res.error ?: "保存任务失败")
            }
        }
    }

    fun deleteSavedTask(taskId: String) {
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeParser.parseUnit(SfsNative.nativeDeleteSyncTask(taskId))
            if (res.ok) {
                loadSavedSyncTasksInternal()
                _uiState.update { cur ->
                    if (cur.wizard.taskId == taskId) {
                        cur.copy(wizard = cur.wizard.copy(taskId = "", taskName = ""))
                    } else {
                        cur
                    }
                }
                showMessage("已删除任务")
            } else {
                showMessage(res.error ?: "删除失败")
            }
        }
    }

    fun cancelActiveJob() {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeCancelActiveJob()
            triggerPollNow()
        }
    }

    fun clearFinishedJob() {
        viewModelScope.launch(Dispatchers.IO) {
            SfsNative.nativeClearFinishedJob()
            triggerPollNow()
        }
    }

    // --- Unified Local & Remote File Browser ---

    fun openBrowser(target: BrowserTarget, deviceId: String? = null) {
        val remoteId = when (target) {
            BrowserTarget.SEND_REMOTE_DIR,
            BrowserTarget.PULL_REMOTE_ITEMS,
            BrowserTarget.SYNC_REMOTE_DIR -> deviceId ?: _uiState.value.selectedSessionId
            BrowserTarget.WIZARD_RIGHT_DIR -> {
                val w = _uiState.value.wizard
                if (w.isLocal) null else (deviceId ?: w.peerDeviceId.takeIf { it.isNotBlank() })
            }
            else -> null
        }
        val needsRemote = target in setOf(
            BrowserTarget.SEND_REMOTE_DIR,
            BrowserTarget.PULL_REMOTE_ITEMS,
            BrowserTarget.SYNC_REMOTE_DIR,
        ) || (target == BrowserTarget.WIZARD_RIGHT_DIR && !_uiState.value.wizard.isLocal)
        if (needsRemote && remoteId == null) {
            showMessage("请先连接一台远程设备")
            return
        }
        val title = when (target) {
            BrowserTarget.SEND_LOCAL_ITEMS -> "选择要发送的本地文件或文件夹"
            BrowserTarget.SEND_REMOTE_DIR -> "选择对方接收文件夹"
            BrowserTarget.PULL_REMOTE_ITEMS -> "选择要接收的远程文件"
            BrowserTarget.PULL_LOCAL_DIR -> "选择手机保存文件夹"
            BrowserTarget.SYNC_LOCAL_DIR -> "选择手机同步文件夹"
            BrowserTarget.SYNC_REMOTE_DIR -> "选择对方同步文件夹"
            BrowserTarget.LOCAL_SYNC_LEFT_DIR -> "选择左侧文件夹"
            BrowserTarget.LOCAL_SYNC_RIGHT_DIR -> "选择右侧文件夹"
            BrowserTarget.WIZARD_LEFT_DIR -> if (_uiState.value.wizard.isLocal) "选择左侧文件夹" else "选择手机文件夹"
            BrowserTarget.WIZARD_RIGHT_DIR -> if (_uiState.value.wizard.isLocal) "选择右侧文件夹" else "选择对方文件夹"
            BrowserTarget.ADD_RESTRICTED_ROOT -> "添加允许对方访问的共享文件夹"
        }
        val pickFolder = target in setOf(
            BrowserTarget.SEND_REMOTE_DIR,
            BrowserTarget.PULL_LOCAL_DIR,
            BrowserTarget.SYNC_LOCAL_DIR,
            BrowserTarget.SYNC_REMOTE_DIR,
            BrowserTarget.LOCAL_SYNC_LEFT_DIR,
            BrowserTarget.LOCAL_SYNC_RIGHT_DIR,
            BrowserTarget.WIZARD_LEFT_DIR,
            BrowserTarget.WIZARD_RIGHT_DIR,
            BrowserTarget.ADD_RESTRICTED_ROOT,
        )
        val multiSelect = !pickFolder

        _uiState.update {
            it.copy(
                browser = BrowserState(
                    target = target,
                    remoteDeviceId = remoteId,
                    title = title,
                    pickFolder = pickFolder,
                    multiSelect = multiSelect,
                    loading = true,
                ),
            )
        }

        browserLoadJob?.cancel()
        val reqSeq = browserReqSeq.incrementAndGet()
        browserLoadJob = viewModelScope.launch(Dispatchers.IO) {
            val rootsRes = if (remoteId != null) {
                NativeParser.parseRoots(SfsNative.nativeGetRemoteRoots(remoteId))
            } else {
                NativeParser.parseRoots(SfsNative.nativeGetLocalRoots())
            }
            if (reqSeq != browserReqSeq.get()) return@launch
            if (!rootsRes.ok || rootsRes.data == null) {
                _uiState.update { st ->
                    st.copy(
                        browser = st.browser?.copy(
                            loading = false,
                            error = rootsRes.error ?: "无法获取目录列表",
                        ),
                    )
                }
                return@launch
            }
            val roots = rootsRes.data
            val rawStart = when (target) {
                BrowserTarget.SEND_REMOTE_DIR -> _uiState.value.sendRemoteDir.ifBlank { roots.defaultPath }
                BrowserTarget.PULL_REMOTE_ITEMS -> _uiState.value.pullRemoteRoot.ifBlank { roots.defaultPath }
                BrowserTarget.PULL_LOCAL_DIR -> _uiState.value.pullLocalDir.ifBlank { roots.defaultPath }
                BrowserTarget.SYNC_LOCAL_DIR -> _uiState.value.syncLocalDir.ifBlank { roots.defaultPath }
                BrowserTarget.SYNC_REMOTE_DIR -> _uiState.value.syncRemoteDir.ifBlank { roots.defaultPath }
                BrowserTarget.LOCAL_SYNC_LEFT_DIR -> _uiState.value.localSyncLeftDir.ifBlank { roots.defaultPath }
                BrowserTarget.LOCAL_SYNC_RIGHT_DIR -> _uiState.value.localSyncRightDir.ifBlank { roots.defaultPath }
                BrowserTarget.WIZARD_LEFT_DIR -> _uiState.value.wizard.leftDir.ifBlank { roots.defaultPath }
                BrowserTarget.WIZARD_RIGHT_DIR -> _uiState.value.wizard.rightDir.ifBlank { roots.defaultPath }
                else -> roots.defaultPath
            }
            // For local browsing, fall back to nearest existing ancestor so first-run Download/ShadowFileSync doesn't error!
            // For remote browsing, never fall back to Android's /storage/emulated/0 on a PC.
            val startPath = if (remoteId == null) {
                nearestExistingLocalDir(rawStart)
                    ?: roots.defaultPath.ifBlank { "/storage/emulated/0" }
            } else {
                rawStart
            }

            _uiState.update { st ->
                st.copy(browser = st.browser?.copy(roots = roots))
            }
            if (startPath.isBlank()) {
                _uiState.update { st ->
                    st.copy(
                        browser = st.browser?.copy(
                            loading = false,
                            error = "对方设备尚未配置任何允许访问的共享目录",
                        ),
                    )
                }
                return@launch
            }
            loadBrowserPath(startPath, bypassCache = false, reqSeq = reqSeq)
        }
    }

    private fun nearestExistingLocalDir(raw: String): String? {
        if (raw.isBlank()) return null
        var f: File? = File(raw)
        while (f != null) {
            if (f.isDirectory) return f.absolutePath
            f = f.parentFile
        }
        return null
    }

    fun closeBrowser() {
        browserLoadJob?.cancel()
        browserReqSeq.incrementAndGet()
        _uiState.update { it.copy(browser = null) }
    }

    fun navigateBrowser(path: String, bypassCache: Boolean = false) {
        if (path.isBlank()) return
        browserLoadJob?.cancel()
        val reqSeq = browserReqSeq.incrementAndGet()
        browserLoadJob = viewModelScope.launch(Dispatchers.IO) {
            loadBrowserPath(path, bypassCache, reqSeq)
        }
    }

    fun toggleBrowserHidden() {
        var currentPath = ""
        _uiState.update { st ->
            currentPath = ""
            val b = st.browser ?: return@update st
            currentPath = b.currentPath
            st.copy(browser = b.copy(showHidden = !b.showHidden))
        }
        if (currentPath.isNotBlank()) {
            navigateBrowser(currentPath, bypassCache = false)
        }
    }

    fun updateBrowserSearch(query: String) {
        _uiState.update { st -> st.copy(browser = st.browser?.copy(searchQuery = query)) }
    }

    fun toggleBrowserSelection(name: String) {
        _uiState.update { st ->
            val b = st.browser ?: return@update st
            val next = if (name in b.selectedNames) b.selectedNames - name else b.selectedNames + name
            st.copy(browser = b.copy(selectedNames = next))
        }
    }

    fun selectAllBrowserVisible() {
        _uiState.update { st ->
            val b = st.browser ?: return@update st
            val q = b.searchQuery.trim()
            val visible = b.page?.entries.orEmpty()
                .filter { it.readable && (q.isEmpty() || it.name.contains(q, ignoreCase = true)) }
                .map { it.name }
                .toSet()
            val next = if (visible.isNotEmpty() && b.selectedNames.containsAll(visible)) {
                b.selectedNames - visible
            } else {
                b.selectedNames + visible
            }
            st.copy(browser = b.copy(selectedNames = next))
        }
    }

    fun retryBrowser() {
        val b = _uiState.value.browser ?: return
        if (b.roots == null || b.currentPath.isBlank()) {
            openBrowser(b.target, b.remoteDeviceId)
        } else {
            val targetPath = b.lastAttemptedPath?.takeIf { it.isNotBlank() }
                ?: b.currentPath.takeIf { it.isNotBlank() }
                ?: b.roots.defaultPath.takeIf { it.isNotBlank() }
            if (targetPath != null) {
                navigateBrowser(targetPath, bypassCache = true)
            } else {
                openBrowser(b.target, b.remoteDeviceId)
            }
        }
    }

    fun consumeBrowserNotice() {
        _uiState.update { st -> st.copy(browser = st.browser?.copy(notice = null)) }
    }

    private fun showBrowserNotice(msg: String) {
        _uiState.update { st ->
            if (st.browser != null) {
                st.copy(browser = st.browser.copy(notice = msg))
            } else {
                st.copy(snackbarMessage = msg)
            }
        }
    }

    fun createFolderInBrowser(name: String) {
        val b = _uiState.value.browser ?: return
        val trimmed = name.trim()
        if (trimmed.isEmpty() || b.currentPath.isBlank()) return
        val curPath = b.currentPath
        viewModelScope.launch(Dispatchers.IO) {
            val raw = if (b.remoteDeviceId != null) {
                SfsNative.nativeRemoteMkdir(b.remoteDeviceId, curPath, trimmed)
            } else {
                SfsNative.nativeLocalMkdir(curPath, trimmed)
            }
            val res = NativeParser.parseUnit(raw)
            if (res.ok) {
                showBrowserNotice("已创建文件夹「$trimmed」")
                val stillHere = _uiState.value.browser?.let {
                    it.currentPath == curPath && it.remoteDeviceId == b.remoteDeviceId
                } == true
                if (stillHere) {
                    val nextSeq = browserReqSeq.incrementAndGet()
                    loadBrowserPath(curPath, bypassCache = true, reqSeq = nextSeq)
                }
            } else {
                showBrowserNotice(res.error ?: "创建文件夹失败")
            }
        }
    }

    private suspend fun loadBrowserPath(path: String, bypassCache: Boolean, reqSeq: Long) {
        val b = _uiState.value.browser ?: return
        if (reqSeq != browserReqSeq.get()) return
        _uiState.update { st ->
            st.copy(
                browser = st.browser?.copy(
                    loading = true,
                    error = null,
                    lastAttemptedPath = path,
                    selectedNames = emptySet(),
                    searchQuery = "",
                ),
            )
        }
        val includeFiles = !b.pickFolder
        val raw = withContext(Dispatchers.IO) {
            if (b.remoteDeviceId != null) {
                SfsNative.nativeListRemoteDir(
                    b.remoteDeviceId,
                    path,
                    includeFiles,
                    b.showHidden,
                    bypassCache,
                )
            } else {
                SfsNative.nativeListLocalDir(path, includeFiles, b.showHidden)
            }
        }
        if (reqSeq != browserReqSeq.get()) return
        val res = NativeParser.parseDirPage(raw)
        _uiState.update { st ->
            val cur = st.browser ?: return@update st
            if (res.ok && res.data != null) {
                st.copy(
                    browser = cur.copy(
                        loading = false,
                        error = null,
                        currentPath = res.data.canonicalPath,
                        page = res.data,
                    ),
                )
            } else {
                st.copy(
                    browser = cur.copy(
                        loading = false,
                        error = res.error ?: "无法读取该目录",
                    ),
                )
            }
        }
    }

    fun confirmBrowserSelection() {
        val b = _uiState.value.browser ?: return
        val curPath = b.currentPath
        if (curPath.isBlank()) {
            closeBrowser()
            return
        }
        when (b.target) {
            BrowserTarget.SEND_LOCAL_ITEMS -> {
                if (b.selectedNames.isEmpty()) {
                    showBrowserNotice("请勾选至少一个文件或文件夹")
                    return
                }
                val base = curPath.trimEnd('/')
                val picked = b.selectedNames.sorted().map { "$base/$it" }
                _uiState.update {
                    it.copy(
                        sendLocalPaths = (it.sendLocalPaths + picked).distinct(),
                        browser = null,
                    )
                }
            }

            BrowserTarget.SEND_REMOTE_DIR -> {
                _uiState.update { it.copy(sendRemoteDir = curPath, browser = null) }
            }

            BrowserTarget.PULL_REMOTE_ITEMS -> {
                if (b.selectedNames.isEmpty()) {
                    showBrowserNotice("请勾选至少一个要接收的文件或文件夹")
                    return
                }
                _uiState.update {
                    it.copy(
                        pullRemoteRoot = curPath,
                        pullRemoteRels = b.selectedNames.sorted(),
                        browser = null,
                    )
                }
            }

            BrowserTarget.PULL_LOCAL_DIR -> {
                _uiState.update { it.copy(pullLocalDir = curPath, browser = null) }
            }

            BrowserTarget.SYNC_LOCAL_DIR -> {
                cancelRunningPreview()
                _uiState.update {
                    it.copy(
                        syncLocalDir = curPath,
                        syncPreview = null,
                        syncPreviewLoading = false,
                        browser = null,
                    )
                }
            }

            BrowserTarget.SYNC_REMOTE_DIR -> {
                cancelRunningPreview()
                _uiState.update {
                    it.copy(
                        syncRemoteDir = curPath,
                        syncPreview = null,
                        syncPreviewLoading = false,
                        browser = null,
                    )
                }
            }

            BrowserTarget.LOCAL_SYNC_LEFT_DIR -> {
                cancelRunningPreview()
                _uiState.update {
                    it.copy(
                        localSyncLeftDir = curPath,
                        localSyncPreview = null,
                        localSyncPreviewLoading = false,
                        browser = null,
                    )
                }
            }

            BrowserTarget.LOCAL_SYNC_RIGHT_DIR -> {
                cancelRunningPreview()
                _uiState.update {
                    it.copy(
                        localSyncRightDir = curPath,
                        localSyncPreview = null,
                        localSyncPreviewLoading = false,
                        browser = null,
                    )
                }
            }

            BrowserTarget.WIZARD_LEFT_DIR -> {
                cancelRunningPreview()
                _uiState.update {
                    it.copy(
                        wizard = it.wizard.copy(
                            leftDir = curPath,
                            preview = null,
                            previewLoading = false,
                        ),
                        browser = null,
                    )
                }
            }

            BrowserTarget.WIZARD_RIGHT_DIR -> {
                cancelRunningPreview()
                _uiState.update {
                    it.copy(
                        wizard = it.wizard.copy(
                            rightDir = curPath,
                            preview = null,
                            previewLoading = false,
                        ),
                        browser = null,
                    )
                }
            }

            BrowserTarget.ADD_RESTRICTED_ROOT -> {
                val snap = _uiState.value.snapshot
                val updated = (snap.restrictedRoots + curPath).distinct()
                setAccessScope(true, updated)
                _uiState.update { it.copy(browser = null) }
            }
        }
    }

    override fun onCleared() {
        pollJob?.cancel()
        browserLoadJob?.cancel()
        previewJob?.cancel()
        // Permanently dispose ConnectivityManager callback, MulticastLock, and NsdManager tied to
        // this ViewModel so any late lifecycle coroutine can never re-start them after onCleared().
        networkHelper.dispose()
        val remaining = activeViewModels.decrementAndGet()
        if (remaining <= 0) {
            // Unify headless handoff and idle teardown strictly inside nativeLifecycleMutex:
            // always leave peer view FIRST, inspect a fresh native snapshot, and only arm FGS
            // headless watch if active work remains and FGS is still live (otherwise fall back
            // to waiting here until idle and calling nativeShutdownIfIdle()).
            shutdownExec.execute {
                var needFallbackWait = false
                runBlocking {
                    nativeLifecycleMutex.withLock {
                        if (activeViewModels.get() <= 0) {
                            runCatching {
                                SfsNative.nativeCancelPreview()
                                SfsNative.nativeClearCachedPreview()
                                SfsNative.nativeLeavePeerView()
                                val fresh = NativeParser.parseSnapshot(
                                    SfsNative.nativePollSnapshot(),
                                ).data
                                val activeNow = fresh?.keepScreenOn == true ||
                                    startingTransfers.get() > 0
                                if (activeNow) {
                                    val handedOff =
                                        TransferForegroundService.enableHeadlessWatch(app)
                                    if (!handedOff) {
                                        needFallbackWait = true
                                    }
                                } else {
                                    TransferForegroundService.stop(app)
                                    SfsNative.nativeShutdownIfIdle()
                                }
                            }
                        }
                    }
                }
                if (needFallbackWait) {
                    while (activeViewModels.get() <= 0) {
                        if (TransferForegroundService.enableHeadlessWatch(app)) {
                            break
                        }
                        val snapNow = runCatching {
                            NativeParser.parseSnapshot(SfsNative.nativePollSnapshot()).data
                        }.getOrNull()
                        if (snapNow == null || !snapNow.keepScreenOn) {
                            runBlocking {
                                nativeLifecycleMutex.withLock {
                                    if (activeViewModels.get() <= 0) {
                                        TransferForegroundService.stop(app)
                                        runCatching { SfsNative.nativeShutdownIfIdle() }
                                    }
                                }
                            }
                            break
                        }
                        runCatching { Thread.sleep(1_000L) }
                    }
                }
            }
        }
        super.onCleared()
    }

    companion object {
        private val activeViewModels = AtomicInteger(0)
        private val nativeLifecycleMutex = Mutex()
        private val shutdownExec = Executors.newSingleThreadExecutor()
    }
}
