package io.shadowfilesync.android

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBars
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Devices
import androidx.compose.material.icons.rounded.ErrorOutline
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.Shield
import androidx.compose.material.icons.rounded.Sync
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import io.shadowfilesync.android.nativebridge.IncomingPair
import io.shadowfilesync.android.nativebridge.SyncOptionsConfig
import io.shadowfilesync.android.ui.components.FileBrowserDialog
import io.shadowfilesync.android.ui.components.IncomingPairDialog
import io.shadowfilesync.android.ui.components.KeepScreenOnBadge
import io.shadowfilesync.android.ui.screens.ConnectScreen
import io.shadowfilesync.android.ui.screens.SettingsScreen
import io.shadowfilesync.android.ui.screens.SyncAdvancedSettingsOverlay
import io.shadowfilesync.android.ui.screens.SyncWizardOverlay
import io.shadowfilesync.android.ui.screens.TransferSyncScreen
import io.shadowfilesync.android.ui.theme.ShadowFileSyncTheme
import io.shadowfilesync.android.viewmodel.AppUiState
import io.shadowfilesync.android.viewmodel.BrowserTarget
import io.shadowfilesync.android.viewmodel.MainTab
import io.shadowfilesync.android.viewmodel.MainViewModel
import io.shadowfilesync.android.viewmodel.SyncWizardState
import io.shadowfilesync.android.viewmodel.WizardStep
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.map

class MainActivity : ComponentActivity() {
    private val viewModel: MainViewModel by viewModels()

    private val notifPermissionLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { /* best effort */ }

    private val legacyStoragePermissionLauncher =
        registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
            viewModel.refreshStoragePermission()
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        requestMaxRefreshRate()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            notifPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }

        setContent {
            val darkTheme = isSystemInDarkTheme()
            DisposableEffect(darkTheme) {
                enableEdgeToEdge(
                    statusBarStyle = SystemBarStyle.auto(
                        Color.TRANSPARENT,
                        Color.TRANSPARENT,
                    ) { darkTheme },
                    navigationBarStyle = SystemBarStyle.auto(
                        Color.TRANSPARENT,
                        Color.TRANSPARENT,
                    ) { darkTheme },
                )
                onDispose {}
            }

            ShadowFileSyncTheme(darkTheme = darkTheme) {
                KeepAwakeEffect(viewModel = viewModel, window = window)

                ShadowFileSyncApp(
                    viewModel = viewModel,
                    onRequestAllFilesAccess = ::openAllFilesAccessSettings,
                )
            }
        }
    }

    override fun onResume() {
        super.onResume()
        requestMaxRefreshRate()
    }

    private fun requestMaxRefreshRate() {
        runCatching {
            val activeDisplay = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                display
            } else {
                @Suppress("DEPRECATION")
                windowManager.defaultDisplay
            } ?: return
            val currentMode = activeDisplay.mode
            val bestMode = activeDisplay.supportedModes
                .filter {
                    it.physicalWidth == currentMode.physicalWidth &&
                        it.physicalHeight == currentMode.physicalHeight
                }
                .maxByOrNull { it.refreshRate }
                ?: return
            val lp = window.attributes
            if (lp.preferredDisplayModeId != bestMode.modeId ||
                lp.preferredRefreshRate != bestMode.refreshRate
            ) {
                lp.preferredDisplayModeId = bestMode.modeId
                lp.preferredRefreshRate = bestMode.refreshRate
                window.attributes = lp
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                window.setFrameRateBoostOnTouchEnabled(true)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.VANILLA_ICE_CREAM) {
                window.isFrameRatePowerSavingsBalanced = false
            }
        }
    }

    override fun onStart() {
        super.onStart()
        viewModel.refreshStoragePermission()
        viewModel.onForegroundChanged(true)
    }

    override fun onStop() {
        if (!isChangingConfigurations) {
            viewModel.onForegroundChanged(false)
        }
        super.onStop()
    }

    private fun openAllFilesAccessSettings() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            runCatching {
                startActivity(
                    Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION).apply {
                        data = Uri.parse("package:$packageName")
                    },
                )
            }.onFailure {
                runCatching {
                    startActivity(Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION))
                }.onFailure {
                    viewModel.showMessage("当前系统不支持打开所有文件访问权限设置页")
                }
            }
        } else {
            legacyStoragePermissionLauncher.launch(
                arrayOf(
                    Manifest.permission.READ_EXTERNAL_STORAGE,
                    Manifest.permission.WRITE_EXTERNAL_STORAGE,
                ),
            )
        }
    }
}

@Composable
private fun ShadowFileSyncApp(
    viewModel: MainViewModel,
    onRequestAllFilesAccess: () -> Unit,
) {
    var showSyncAdvanced by remember { mutableStateOf(false) }

    Box(modifier = Modifier.fillMaxSize()) {
        // Main tabbed Scaffold (paused while covered by opaque full-screen overlays so 200ms
        // background polling causes ZERO hidden-tab recompositions at 120Hz!)
        MainScaffoldHost(
            viewModel = viewModel,
            showSyncAdvanced = showSyncAdvanced,
            onRequestAllFilesAccess = onRequestAllFilesAccess,
        )

        // Full-screen Guided Sync Wizard Overlay (isolated StateFlow host)
        SyncWizardOverlayHost(
            viewModel = viewModel,
            onOpenAdvanced = { showSyncAdvanced = true },
        )

        // Full-screen Desktop-Parity Advanced Sync Settings Overlay (isolated StateFlow host)
        if (showSyncAdvanced) {
            SyncAdvancedSettingsOverlayHost(
                viewModel = viewModel,
                onDismiss = { showSyncAdvanced = false },
            )
        }

        // Full-screen Local & Remote File/Folder Browser Overlay (isolated StateFlow host)
        FileBrowserOverlayHost(viewModel = viewModel)

        // Sleek Floating Auto-Dismissing Capsule Toast (isolated StateFlow host)
        FloatingToastHost(
            viewModel = viewModel,
            modifier = Modifier.align(Alignment.TopCenter),
        )
    }

    // Incoming SAS pairing confirmation modal (isolated StateFlow host)
    IncomingPairDialogHost(viewModel = viewModel)
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun MainScaffoldHost(
    viewModel: MainViewModel,
    showSyncAdvanced: Boolean,
    onRequestAllFilesAccess: () -> Unit,
) {
    val overlayCoveringFlow = remember(viewModel, showSyncAdvanced) {
        viewModel.uiState
            .map { st ->
                showSyncAdvanced || st.browser != null || st.wizard.step != WizardStep.HOME
            }
            .distinctUntilChanged()
    }
    val overlayCovering by overlayCoveringFlow.collectAsState(initial = showSyncAdvanced)

    val mainStateFlow = remember(viewModel, showSyncAdvanced) {
        viewModel.uiState
            .filter { st ->
                !showSyncAdvanced && st.browser == null && st.wizard.step == WizardStep.HOME
            }
            .map { st ->
                st.copy(
                    snackbarMessage = null,
                    wizard = SyncWizardState(),
                    browser = null,
                )
            }
            .distinctUntilChanged()
    }
    val initialState = remember(viewModel) {
        viewModel.uiState.value.copy(
            snackbarMessage = null,
            wizard = SyncWizardState(),
            browser = null,
        )
    }
    val uiState by mainStateFlow.collectAsState(initial = initialState)
    val scrollBehavior = TopAppBarDefaults.pinnedScrollBehavior()

    BackHandler(
        enabled = !overlayCovering && uiState.currentTab != MainTab.CONNECT,
    ) {
        viewModel.selectTab(MainTab.CONNECT)
    }

    val title = when (uiState.currentTab) {
        MainTab.CONNECT -> "ShadowFileSync"
        MainTab.TRANSFER -> "同步"
        MainTab.SETTINGS -> "设置"
    }

    val barAndCutout = WindowInsets.systemBars.union(WindowInsets.displayCutout)

    Scaffold(
        modifier = Modifier.nestedScroll(scrollBehavior.nestedScrollConnection),
        contentWindowInsets = barAndCutout,
        containerColor = MaterialTheme.colorScheme.background,
        topBar = {
            TopAppBar(
                scrollBehavior = scrollBehavior,
                windowInsets = barAndCutout.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal),
                title = {
                    Text(
                        text = title,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                        softWrap = false,
                        overflow = TextOverflow.Ellipsis,
                    )
                },
                actions = {
                    if (uiState.snapshot.keepScreenOn) {
                        KeepScreenOnBadge(
                            text = "屏幕常亮中",
                            modifier = Modifier.padding(end = 12.dp),
                        )
                    }
                },
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.background,
                    scrolledContainerColor = MaterialTheme.colorScheme.surface,
                ),
            )
        },
        bottomBar = {
            Column {
                HorizontalDivider(
                    thickness = 0.5.dp,
                    color = MaterialTheme.colorScheme.outlineVariant,
                )
                NavigationBar(
                    containerColor = MaterialTheme.colorScheme.surface,
                    windowInsets = barAndCutout.only(WindowInsetsSides.Bottom + WindowInsetsSides.Horizontal),
                ) {
                    val activeCount = uiState.snapshot.activeSessions.size +
                        if (uiState.snapshot.isServing) 1 else 0
                    val jobRunning = uiState.snapshot.activeJob?.running == true

                    NavigationBarItem(
                        selected = uiState.currentTab == MainTab.CONNECT,
                        onClick = { viewModel.selectTab(MainTab.CONNECT) },
                        icon = {
                            BadgedBox(
                                badge = {
                                    if (activeCount > 0) {
                                        Badge { Text(activeCount.toString()) }
                                    }
                                },
                            ) {
                                Icon(Icons.Rounded.Devices, contentDescription = "联机")
                            }
                        },
                        label = {
                            Text(
                                "联机",
                                maxLines = 1,
                                softWrap = false,
                                overflow = TextOverflow.Ellipsis,
                            )
                        },
                    )

                    NavigationBarItem(
                        selected = uiState.currentTab == MainTab.TRANSFER,
                        onClick = { viewModel.selectTab(MainTab.TRANSFER) },
                        icon = {
                            if (jobRunning) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(20.dp),
                                    strokeWidth = 2.2.dp,
                                )
                            } else {
                                Icon(Icons.Rounded.Sync, contentDescription = "同步")
                            }
                        },
                        label = {
                            Text(
                                "同步",
                                maxLines = 1,
                                softWrap = false,
                                overflow = TextOverflow.Ellipsis,
                            )
                        },
                    )

                    NavigationBarItem(
                        selected = uiState.currentTab == MainTab.SETTINGS,
                        onClick = { viewModel.selectTab(MainTab.SETTINGS) },
                        icon = { Icon(Icons.Rounded.Shield, contentDescription = "设置") },
                        label = {
                            Text(
                                "设置",
                                maxLines = 1,
                                softWrap = false,
                                overflow = TextOverflow.Ellipsis,
                            )
                        },
                    )
                }
            }
        },
    ) { innerPadding ->
        Box(
            modifier = Modifier
                .fillMaxSize()
                .padding(innerPadding)
                .consumeWindowInsets(innerPadding)
                .imePadding(),
            contentAlignment = Alignment.TopCenter,
        ) {
            Box(
                modifier = Modifier
                    .widthIn(max = 680.dp)
                    .fillMaxSize(),
            ) {
                when (uiState.currentTab) {
                    MainTab.CONNECT -> ConnectScreen(
                        uiState = uiState,
                        onRequestStoragePermission = onRequestAllFilesAccess,
                        onEditDeviceName = viewModel::setDeviceName,
                        onRefreshNetwork = viewModel::refreshNetwork,
                        onConnectDiscovered = viewModel::connectDiscovered,
                        onConnectManual = viewModel::connectManual,
                        onCancelOutgoing = viewModel::cancelOutgoing,
                        onDisconnectServing = viewModel::disconnectServing,
                        onToggleReadOnly = viewModel::setReadOnly,
                        onDisconnectSession = viewModel::disconnectController,
                        onRemoveSession = viewModel::removeAndDisconnectPeer,
                        onRepairSession = viewModel::repairConnectedPeer,
                        onQuickSyncWith = viewModel::startSyncWizardWithPeer,
                        onCopiedNotice = viewModel::showMessage,
                    )

                    MainTab.TRANSFER -> TransferSyncScreen(
                        uiState = uiState,
                        onRequestStoragePermission = onRequestAllFilesAccess,
                        onStartNewWizard = viewModel::startNewSyncWizard,
                        onOpenSavedTask = viewModel::openSavedTask,
                        onDeleteSavedTask = viewModel::deleteSavedTask,
                        onCancelJob = viewModel::cancelActiveJob,
                        onClearJob = viewModel::clearFinishedJob,
                    )

                    MainTab.SETTINGS -> SettingsScreen(
                        uiState = uiState,
                        onRequestStoragePermission = onRequestAllFilesAccess,
                        onSetAutoAcceptTrusted = viewModel::setAutoAcceptTrusted,
                        onSetReadOnly = viewModel::setReadOnly,
                        onSetAccessScope = viewModel::setAccessScope,
                        onAddRestrictedRoot = { viewModel.openBrowser(BrowserTarget.ADD_RESTRICTED_ROOT) },
                        onRemoveRestrictedRoot = viewModel::removeRestrictedRoot,
                        onSetBufferMib = viewModel::setBufferMib,
                        onConnectTrusted = viewModel::connectTrusted,
                        onForgetTrusted = viewModel::forgetTrusted,
                        onCopiedNotice = viewModel::showMessage,
                    )
                }
            }
        }
    }
}

@Immutable
private data class ToastHostState(
    val text: String,
    val isError: Boolean,
)

@Composable
private fun FloatingToastHost(
    viewModel: MainViewModel,
    modifier: Modifier = Modifier,
) {
    val toastFlow = remember(viewModel) {
        viewModel.uiState
            .map { st ->
                val peerErr = st.snapshot.lastError.trim()
                val snackMsg = st.snackbarMessage?.trim().orEmpty()
                val isError = peerErr.isNotEmpty()
                ToastHostState(
                    text = if (isError) peerErr else snackMsg,
                    isError = isError,
                )
            }
            .distinctUntilChanged()
    }
    val toast by toastFlow.collectAsState(initial = ToastHostState("", false))
    val toastText = toast.text
    val toastIsError = toast.isError

    LaunchedEffect(toastText, toastIsError) {
        if (toastText.isNotEmpty()) {
            delay(4000L)
            if (toastIsError) {
                viewModel.clearBannerError()
            } else {
                viewModel.consumeSnackbar()
            }
        }
    }

    val barAndCutout = WindowInsets.systemBars.union(WindowInsets.displayCutout)
    AnimatedVisibility(
        visible = toastText.isNotEmpty(),
        enter = slideInVertically { -it } + fadeIn(),
        exit = slideOutVertically { -it } + fadeOut(),
        modifier = modifier
            .windowInsetsPadding(
                barAndCutout.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal),
            )
            .padding(horizontal = 24.dp, vertical = 10.dp),
    ) {
        Surface(
            shape = RoundedCornerShape(999.dp),
            color = MaterialTheme.colorScheme.inverseSurface,
            shadowElevation = 6.dp,
            modifier = Modifier.widthIn(min = 160.dp, max = 380.dp),
        ) {
            Row(
                modifier = Modifier.padding(start = 12.dp, end = 6.dp, top = 7.dp, bottom = 7.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Icon(
                    imageVector = if (toastIsError) Icons.Rounded.ErrorOutline else Icons.Rounded.Info,
                    contentDescription = null,
                    tint = if (toastIsError) androidx.compose.ui.graphics.Color(0xFFF87171)
                    else MaterialTheme.colorScheme.inverseOnSurface,
                    modifier = Modifier.size(16.dp),
                )
                Text(
                    text = toastText,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.inverseOnSurface,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                IconButton(
                    onClick = {
                        if (toastIsError) {
                            viewModel.clearBannerError()
                        } else {
                            viewModel.consumeSnackbar()
                        }
                    },
                    modifier = Modifier.size(26.dp),
                ) {
                    Icon(
                        Icons.Rounded.Close,
                        contentDescription = "关闭提示",
                        tint = MaterialTheme.colorScheme.inverseOnSurface.copy(alpha = 0.78f),
                        modifier = Modifier.size(14.dp),
                    )
                }
            }
        }
    }
}

@Immutable
private data class IncomingPairHostState(
    val pendingIncoming: IncomingPair?,
    val defaultReadOnly: Boolean,
)

@Composable
private fun IncomingPairDialogHost(viewModel: MainViewModel) {
    val pairFlow = remember(viewModel) {
        viewModel.uiState
            .map { st ->
                IncomingPairHostState(
                    pendingIncoming = st.snapshot.pendingIncoming,
                    defaultReadOnly = st.snapshot.readOnly,
                )
            }
            .distinctUntilChanged()
    }
    val hostState by pairFlow.collectAsState(initial = IncomingPairHostState(null, false))
    hostState.pendingIncoming?.let { incoming ->
        IncomingPairDialog(
            pair = incoming,
            defaultReadOnly = hostState.defaultReadOnly,
            onRespond = viewModel::answerIncoming,
        )
    }
}

@Immutable
private data class AdvancedSettingsHostState(
    val options: SyncOptionsConfig,
    val remoteHasRecycleBin: Boolean,
)

@Composable
private fun SyncAdvancedSettingsOverlayHost(
    viewModel: MainViewModel,
    onDismiss: () -> Unit,
) {
    val stateFlow = remember(viewModel) {
        viewModel.uiState
            .map { st ->
                val activeWizardPeer = st.snapshot.activeSessions.find {
                    it.deviceId == st.wizard.peerDeviceId
                }
                AdvancedSettingsHostState(
                    options = st.wizard.options,
                    remoteHasRecycleBin = !st.wizard.isLocal &&
                        activeWizardPeer?.hasRecycleBin() == true,
                )
            }
            .distinctUntilChanged()
    }
    val initial = remember(viewModel) {
        val st = viewModel.uiState.value
        val activeWizardPeer = st.snapshot.activeSessions.find {
            it.deviceId == st.wizard.peerDeviceId
        }
        AdvancedSettingsHostState(
            options = st.wizard.options,
            remoteHasRecycleBin = !st.wizard.isLocal &&
                activeWizardPeer?.hasRecycleBin() == true,
        )
    }
    val hostState by stateFlow.collectAsState(initial = initial)
    SyncAdvancedSettingsOverlay(
        options = hostState.options,
        remoteHasRecycleBin = hostState.remoteHasRecycleBin,
        onUpdateOptions = viewModel::updateWizardOptions,
        onDismiss = onDismiss,
    )
}

@Composable
private fun KeepAwakeEffect(
    viewModel: MainViewModel,
    window: android.view.Window,
) {
    val keepAwakeFlow = remember(viewModel) {
        viewModel.uiState.map { it.snapshot.keepScreenOn }.distinctUntilChanged()
    }
    val keepAwake by keepAwakeFlow.collectAsState(initial = false)
    DisposableEffect(keepAwake) {
        if (keepAwake) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
        onDispose {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }
}

@Immutable
private data class WizardHostState(
    val uiState: AppUiState,
    val peerReadOnly: Boolean,
)

@Composable
private fun SyncWizardOverlayHost(
    viewModel: MainViewModel,
    onOpenAdvanced: () -> Unit,
) {
    val wizardStateFlow = remember(viewModel) {
        viewModel.uiState
            .map { st ->
                val wiz = st.wizard
                if (wiz.step == WizardStep.HOME) {
                    null
                } else {
                    val rawSnap = st.snapshot
                    val peerReadOnly = !wiz.isLocal &&
                        rawSnap.activeSessions.find { it.deviceId == wiz.peerDeviceId }?.readOnly == true
                    val runningStub = rawSnap.activeJob?.takeIf { it.running }?.let {
                        io.shadowfilesync.android.nativebridge.ActiveJob(
                            jobId = it.jobId,
                            kind = it.kind,
                            running = true,
                            completed = false,
                            failed = false,
                            error = "",
                            currentFile = "",
                            itemsDone = 0L,
                            itemsTotal = 0L,
                            bytesDone = 0L,
                            bytesTotal = 0L,
                            speedBps = 0L,
                            summary = null,
                        )
                    }
                    // Project ONLY fields relevant to the active Wizard step so 200ms background
                    // snapshot polls (rttMs, bytesSent/Recv, serving, discoveredPeers) cause ZERO
                    // recompositions while scrolling WizardStep.PREVIEW at 120Hz!
                    val scopedSnap = when (wiz.step) {
                        WizardStep.FOLDERS -> io.shadowfilesync.android.nativebridge.Snapshot(
                            activeSessions = rawSnap.activeSessions.map { s ->
                                s.copy(rttMs = 0.0, bytesSent = 0L, bytesRecv = 0L)
                            },
                            discoveredPeers = rawSnap.discoveredPeers,
                            trustedPeers = rawSnap.trustedPeers,
                            outgoingConnect = rawSnap.outgoingConnect,
                        )
                        WizardStep.RULES -> io.shadowfilesync.android.nativebridge.Snapshot(
                            activeSessions = rawSnap.activeSessions.map { s ->
                                s.copy(rttMs = 0.0, bytesSent = 0L, bytesRecv = 0L)
                            },
                            activeJob = runningStub,
                        )
                        WizardStep.PREVIEW -> io.shadowfilesync.android.nativebridge.Snapshot(
                            previewStatus = if (wiz.previewLoading) rawSnap.previewStatus else null,
                            activeJob = runningStub,
                        )
                        WizardStep.RUNNING -> io.shadowfilesync.android.nativebridge.Snapshot(
                            keepScreenOn = rawSnap.keepScreenOn,
                            activeJob = rawSnap.activeJob,
                        )
                        WizardStep.HOME -> io.shadowfilesync.android.nativebridge.Snapshot()
                    }
                    WizardHostState(
                        uiState = AppUiState(
                            hasAllFilesAccess = st.hasAllFilesAccess,
                            snapshot = scopedSnap,
                            wizard = wiz,
                            // Only track open/closed boolean for BackHandler so FileBrowser scrolling
                            // never triggers Wizard recompositions either!
                            browser = if (st.browser != null) {
                                io.shadowfilesync.android.viewmodel.BrowserState(
                                    target = BrowserTarget.WIZARD_LEFT_DIR,
                                    title = "",
                                    pickFolder = true,
                                    multiSelect = false,
                                    loading = false,
                                )
                            } else null,
                        ),
                        peerReadOnly = peerReadOnly,
                    )
                }
            }
            .distinctUntilChanged()
    }
    val scopedState by wizardStateFlow.collectAsState(initial = null)
    scopedState?.let { hostState ->
        SyncWizardOverlay(
            uiState = hostState.uiState,
            peerReadOnly = hostState.peerReadOnly,
            onRefreshNetwork = viewModel::refreshNetwork,
            onConnectDiscovered = viewModel::connectDiscovered,
            onConnectTrusted = viewModel::connectTrusted,
            onConnectManual = viewModel::connectManual,
            onCancelOutgoing = viewModel::cancelOutgoing,
            onOpenBrowser = { target -> viewModel.openBrowser(target) },
            onCloseWizard = viewModel::closeSyncWizard,
            onSetStep = viewModel::setWizardStep,
            onSetTargetLocal = viewModel::setWizardTargetLocal,
            onSelectPeer = viewModel::setWizardPeer,
            onSwapLocalDirs = viewModel::swapWizardLocalDirs,
            onUpdateOptions = viewModel::updateWizardOptions,
            onPreviewSync = viewModel::previewWizardSync,
            onCancelPreview = viewModel::cancelRunningPreview,
            onSetPreviewFilter = viewModel::setWizardPreviewFilter,
            onSetPreviewSearch = viewModel::setWizardPreviewSearch,
            onLoadMorePreview = viewModel::loadMoreWizardPreviewItems,
            onOverrideItem = { rel, act ->
                viewModel.overrideWizardPreviewItems(mapOf(rel to act))
            },
            onResolveAllConflicts = viewModel::resolveAllWizardConflicts,
            onExecuteSync = viewModel::executeWizardSync,
            onCancelJob = viewModel::cancelActiveJob,
            onSaveTask = viewModel::saveWizardAsTask,
            onOpenAdvanced = onOpenAdvanced,
        )
    }
}

@Composable
private fun FileBrowserOverlayHost(viewModel: MainViewModel) {
    val browserFlow = remember(viewModel) {
        viewModel.uiState.map { it.browser }.distinctUntilChanged()
    }
    val browser by browserFlow.collectAsState(initial = null)
    browser?.let { state ->
        FileBrowserDialog(
            state = state,
            onDismiss = viewModel::closeBrowser,
            onNavigate = viewModel::navigateBrowser,
            onRetry = viewModel::retryBrowser,
            onToggleHidden = viewModel::toggleBrowserHidden,
            onSearchChange = viewModel::updateBrowserSearch,
            onToggleSelect = viewModel::toggleBrowserSelection,
            onSelectAll = viewModel::selectAllBrowserVisible,
            onCreateFolder = viewModel::createFolderInBrowser,
            onConfirm = viewModel::confirmBrowserSelection,
            onConsumeNotice = viewModel::consumeBrowserNotice,
        )
    }
}
