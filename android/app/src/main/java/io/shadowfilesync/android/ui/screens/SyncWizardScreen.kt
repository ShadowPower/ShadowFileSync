package io.shadowfilesync.android.ui.screens

import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBars
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.automirrored.rounded.ArrowForward
import androidx.compose.material.icons.automirrored.rounded.CompareArrows
import androidx.compose.material.icons.automirrored.rounded.KeyboardArrowRight
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.AddCircleOutline
import androidx.compose.material.icons.rounded.ArrowDownward
import androidx.compose.material.icons.rounded.ArrowUpward
import androidx.compose.material.icons.rounded.Block
import androidx.compose.material.icons.rounded.BookmarkBorder
import androidx.compose.material.icons.rounded.Check
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.CreateNewFolder
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material.icons.rounded.Devices
import androidx.compose.material.icons.rounded.Edit
import androidx.compose.material.icons.rounded.ErrorOutline
import androidx.compose.material.icons.rounded.FileCopy
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.Link
import androidx.compose.material.icons.rounded.MoreVert
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.Smartphone
import androidx.compose.material.icons.rounded.SwapVert
import androidx.compose.material.icons.rounded.Sync
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material.icons.rounded.WarningAmber
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.painter.Painter
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.rememberVectorPainter
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.PlatformTextStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.shadowfilesync.android.nativebridge.ActiveJob
import io.shadowfilesync.android.nativebridge.ActiveSession
import io.shadowfilesync.android.nativebridge.PreviewStatus
import io.shadowfilesync.android.nativebridge.SavedSyncTask
import io.shadowfilesync.android.nativebridge.Snapshot
import io.shadowfilesync.android.nativebridge.SyncActionItem
import io.shadowfilesync.android.nativebridge.SyncCompareMode
import io.shadowfilesync.android.nativebridge.SyncDeletionMode
import io.shadowfilesync.android.nativebridge.SyncFilterGroups
import io.shadowfilesync.android.nativebridge.SyncFiltersConfig
import io.shadowfilesync.android.nativebridge.SyncIgnoreFiles
import io.shadowfilesync.android.nativebridge.SyncMode
import io.shadowfilesync.android.nativebridge.SyncOptionsConfig
import io.shadowfilesync.android.nativebridge.SyncVersionStyle
import io.shadowfilesync.android.ui.components.DeviceAvatar
import io.shadowfilesync.android.ui.components.DirectionStatusPill
import io.shadowfilesync.android.ui.components.FormatUtils
import io.shadowfilesync.android.ui.components.KeepScreenOnBadge
import io.shadowfilesync.android.ui.components.SasCodeVisual
import io.shadowfilesync.android.ui.components.SectionHeader
import io.shadowfilesync.android.ui.components.SfsCard
import io.shadowfilesync.android.ui.components.SfsSegmentedPill
import io.shadowfilesync.android.ui.components.StatusPill
import io.shadowfilesync.android.ui.components.deviceIconFor
import io.shadowfilesync.android.ui.theme.LocalSfsColors
import io.shadowfilesync.android.ui.theme.tabular
import io.shadowfilesync.android.viewmodel.AppUiState
import io.shadowfilesync.android.viewmodel.BrowserTarget
import io.shadowfilesync.android.viewmodel.SyncWizardState
import io.shadowfilesync.android.viewmodel.WizardStep
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

private enum class PrimaryModeFamily(val title: String, val desc: String, val icon: ImageVector) {
    TWO_WAY(
        title = "双向同步",
        desc = "两边新文件自动互通，并自动识别删除与冲突",
        icon = Icons.Rounded.Sync,
    ),
    MIRROR(
        title = "镜像同步",
        desc = "以来源文件夹为准，让目标文件夹与来源完全一致",
        icon = Icons.Rounded.FileCopy,
    ),
    UPDATE(
        title = "增量更新",
        desc = "只复制新增和修改过的文件，不删除已有文件",
        icon = Icons.Rounded.AddCircleOutline,
    ),
}

// --- Tab 2 Home: Saved Tasks + New Sync Entry ---

@Composable
fun SyncHomeContent(
    savedTasks: List<SavedSyncTask>,
    sessions: List<ActiveSession>,
    busy: Boolean,
    onStartNew: () -> Unit,
    onRunTask: (SavedSyncTask) -> Unit,
    onEditTask: (SavedSyncTask) -> Unit,
    onDeleteTask: (String) -> Unit,
) {
    var pendingDeleteTask by remember { mutableStateOf<SavedSyncTask?>(null) }

    Column(verticalArrangement = Arrangement.spacedBy(16.dp)) {
        SfsCard(contentPadding = PaddingValues(20.dp)) {
            Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(14.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .size(46.dp)
                            .clip(RoundedCornerShape(14.dp))
                            .background(MaterialTheme.colorScheme.primaryContainer),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            Icons.Rounded.Sync,
                            contentDescription = null,
                            tint = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.size(24.dp),
                        )
                    }
                    Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            text = "新建文件夹同步",
                            style = MaterialTheme.typography.titleMedium,
                        )
                        Text(
                            text = "支持本机文件夹或联机设备同步",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
                Button(
                    onClick = onStartNew,
                    enabled = !busy,
                    shape = RoundedCornerShape(14.dp),
                    modifier = Modifier.fillMaxWidth(),
                    contentPadding = PaddingValues(vertical = 13.dp),
                ) {
                    Icon(Icons.Rounded.Add, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(6.dp))
                    Text("新建同步", maxLines = 1, softWrap = false)
                }
            }
        }

        if (savedTasks.isNotEmpty()) {
            SectionHeader(title = "常用同步任务 (${savedTasks.size})")
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                savedTasks.forEach { task ->
                    SavedTaskCard(
                        task = task,
                        peerOnline = task.isLocal || sessions.any { it.deviceId == task.peerDeviceId },
                        busy = busy,
                        onRun = { onRunTask(task) },
                        onEdit = { onEditTask(task) },
                        onDelete = { pendingDeleteTask = task },
                    )
                }
            }
        }
    }

    pendingDeleteTask?.let { task ->
        AlertDialog(
            onDismissRequest = { pendingDeleteTask = null },
            title = { Text("删除同步任务？") },
            text = { Text("仅删除任务记录「${task.name}」，不会删除手机或电脑上的任何文件。") },
            confirmButton = {
                Button(
                    onClick = {
                        onDeleteTask(task.id)
                        pendingDeleteTask = null
                    },
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                ) { Text("删除") }
            },
            dismissButton = {
                TextButton(onClick = { pendingDeleteTask = null }) { Text("取消") }
            },
        )
    }
}

@Composable
private fun SavedTaskCard(
    task: SavedSyncTask,
    peerOnline: Boolean,
    busy: Boolean,
    onRun: () -> Unit,
    onEdit: () -> Unit,
    onDelete: () -> Unit,
) {
    val colors = LocalSfsColors.current
    var menuOpen by remember { mutableStateOf(false) }
    val modeLabel = if (task.isLocal) task.options.mode.localLabel else task.options.mode.label
    val timeText = remember(task.lastSyncTs) {
        if (task.lastSyncTs <= 0L) "尚未同步"
        else SimpleDateFormat("MM-dd HH:mm", Locale.getDefault()).format(Date(task.lastSyncTs * 1000L))
    }

    SfsCard(
        modifier = Modifier
            .clip(RoundedCornerShape(20.dp))
            .clickable(enabled = !busy, onClick = onRun),
        contentPadding = PaddingValues(16.dp),
    ) {
        Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = task.name,
                    style = MaterialTheme.typography.titleSmall,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                Spacer(Modifier.width(8.dp))
                StatusPill(
                    text = if (task.isLocal) "本机" else task.peerDeviceName.ifBlank { "联机设备" },
                    containerColor = if (peerOnline) MaterialTheme.colorScheme.primaryContainer
                    else MaterialTheme.colorScheme.surfaceContainerHigh,
                    contentColor = if (peerOnline) MaterialTheme.colorScheme.onPrimaryContainer
                    else MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Box {
                    IconButton(onClick = { menuOpen = true }, modifier = Modifier.size(36.dp)) {
                        Icon(Icons.Rounded.MoreVert, contentDescription = "更多操作", modifier = Modifier.size(18.dp))
                    }
                    DropdownMenu(expanded = menuOpen, onDismissRequest = { menuOpen = false }) {
                        DropdownMenuItem(
                            text = { Text("修改规则") },
                            leadingIcon = { Icon(Icons.Rounded.Edit, contentDescription = null) },
                            onClick = {
                                menuOpen = false
                                onEdit()
                            },
                        )
                        DropdownMenuItem(
                            text = { Text("删除任务", color = MaterialTheme.colorScheme.error) },
                            leadingIcon = {
                                Icon(
                                    Icons.Rounded.DeleteOutline,
                                    contentDescription = null,
                                    tint = MaterialTheme.colorScheme.error,
                                )
                            },
                            onClick = {
                                menuOpen = false
                                onDelete()
                            },
                        )
                    }
                }
            }

            Column(verticalArrangement = Arrangement.spacedBy(3.dp)) {
                Text(
                    text = FormatUtils.formatDisplayPath(task.leftDir),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = "→  ${FormatUtils.formatDisplayPath(task.rightDir)}",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    StatusPill(
                        text = modeLabel,
                        containerColor = MaterialTheme.colorScheme.surfaceContainer,
                        contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Text(
                        text = timeText,
                        style = MaterialTheme.typography.labelSmall.tabular(),
                        color = colors.mutedText,
                    )
                }
                FilledTonalButton(
                    onClick = onRun,
                    enabled = !busy,
                    shape = RoundedCornerShape(12.dp),
                    contentPadding = PaddingValues(horizontal = 14.dp, vertical = 8.dp),
                ) {
                    Text("开始对比", maxLines = 1, softWrap = false)
                }
            }
        }
    }
}

// --- Full-Screen Edge-to-Edge Guided Sync Wizard Overlay ---

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun SyncWizardOverlay(
    uiState: AppUiState,
    peerReadOnly: Boolean = false,
    onRefreshNetwork: () -> Unit,
    onConnectDiscovered: (String) -> Unit,
    onConnectTrusted: (String) -> Unit,
    onConnectManual: (String) -> Unit,
    onCancelOutgoing: () -> Unit,
    onOpenBrowser: (BrowserTarget) -> Unit,
    onCloseWizard: () -> Unit,
    onSetStep: (WizardStep) -> Unit,
    onSetTargetLocal: (Boolean) -> Unit,
    onSelectPeer: (String) -> Unit,
    onSwapLocalDirs: () -> Unit,
    onUpdateOptions: ((SyncOptionsConfig) -> SyncOptionsConfig) -> Unit,
    onPreviewSync: () -> Unit,
    onCancelPreview: () -> Unit,
    onSetPreviewFilter: (String) -> Unit,
    onSetPreviewSearch: (String) -> Unit,
    onLoadMorePreview: () -> Unit,
    onOverrideItem: (String, String) -> Unit,
    onResolveAllConflicts: (String) -> Unit,
    onExecuteSync: () -> Unit,
    onCancelJob: () -> Unit,
    onSaveTask: (String) -> Unit,
    onOpenAdvanced: () -> Unit,
) {
    val wizard = uiState.wizard
    val remoteReadOnly = !wizard.isLocal && peerReadOnly
    val anyJobRunning = uiState.snapshot.activeJob?.running == true
    val activeJob = uiState.snapshot.activeJob?.takeIf {
        wizard.runningJobId == 0L || it.jobId == wizard.runningJobId
    }
    // On RUNNING, treat `activeJob == null` (brief window before first poll matches `runningJobId`)
    // as actively running so `"同步完成"` & `"完成"` buttons never flash on sync launch!
    val wizardJobRunning = wizard.step == WizardStep.RUNNING &&
        (activeJob == null || activeJob.running)
    val barAndCutout = WindowInsets.systemBars.union(WindowInsets.displayCutout)

    var searchExpanded by remember(wizard.preview?.previewId) { mutableStateOf(false) }
    var showSaveTaskDialog by remember { mutableStateOf(false) }
    var editingItem by remember(wizard.step, wizard.preview?.previewId) { mutableStateOf<SyncActionItem?>(null) }
    var confirmPermanentDelete by remember(wizard.step, wizard.preview?.previewId) { mutableStateOf(false) }

    val handleBack: () -> Unit = {
        when (wizard.step) {
            WizardStep.PREVIEW -> {
                if (searchExpanded || wizard.previewSearch.isNotEmpty()) {
                    searchExpanded = false
                    onSetPreviewSearch("")
                } else {
                    onSetStep(WizardStep.RULES)
                }
            }
            WizardStep.RULES -> onSetStep(WizardStep.FOLDERS)
            WizardStep.FOLDERS -> onCloseWizard()
            WizardStep.RUNNING -> {
                if (!wizardJobRunning) onCloseWizard()
            }
            WizardStep.HOME -> onCloseWizard()
        }
    }

    BackHandler(enabled = uiState.browser == null && editingItem == null, onBack = handleBack)

    val stepProgressTarget = when (wizard.step) {
        WizardStep.FOLDERS -> 0.33f
        WizardStep.RULES -> 0.66f
        WizardStep.PREVIEW -> 1.0f
        WizardStep.RUNNING -> 1.0f
        WizardStep.HOME -> 0f
    }
    val stepProgress by animateFloatAsState(targetValue = stepProgressTarget, label = "wiz_prog")

    val headerTitle = when (wizard.step) {
        WizardStep.FOLDERS -> "选择同步文件夹"
        WizardStep.RULES -> "选择同步方式"
        WizardStep.PREVIEW -> "核对同步清单"
        WizardStep.RUNNING -> when {
            activeJob == null || activeJob.running -> "正在同步"
            activeJob.failed -> "同步失败"
            else -> "同步完成"
        }
        WizardStep.HOME -> "文件夹同步"
    }

    Surface(
        modifier = Modifier
            .fillMaxSize()
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClick = {},
            ),
        color = MaterialTheme.colorScheme.background,
    ) {
        Scaffold(
            modifier = Modifier.fillMaxSize(),
            contentWindowInsets = WindowInsets(0),
            containerColor = MaterialTheme.colorScheme.background,
            topBar = {
                Surface(color = MaterialTheme.colorScheme.surface) {
                    Column(
                        modifier = Modifier.windowInsetsPadding(
                            barAndCutout.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal),
                        ),
                    ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 4.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            if (wizard.step != WizardStep.RUNNING || !wizardJobRunning) {
                                IconButton(onClick = handleBack) {
                                    Icon(
                                        imageVector = if (wizard.step == WizardStep.FOLDERS || wizard.step == WizardStep.RUNNING) {
                                            Icons.Rounded.Close
                                        } else {
                                            Icons.AutoMirrored.Rounded.ArrowBack
                                        },
                                        contentDescription = "返回",
                                    )
                                }
                            } else {
                                Spacer(Modifier.width(16.dp))
                            }
                            Text(
                                text = headerTitle,
                                style = MaterialTheme.typography.titleMedium,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                                modifier = Modifier.weight(1f),
                            )
                            if (wizard.step == WizardStep.PREVIEW && wizard.preview != null) {
                                if (wizard.preview.totalItems > 0 || wizard.preview.equalCount > 0) {
                                    IconButton(
                                        onClick = {
                                            if (searchExpanded) {
                                                if (wizard.previewSearch.isNotEmpty()) {
                                                    onSetPreviewSearch("")
                                                }
                                                searchExpanded = false
                                            } else {
                                                if (wizard.preview.totalItems == 0 &&
                                                    wizard.preview.equalCount > 0 &&
                                                    wizard.previewFilter == "diff"
                                                ) {
                                                    onSetPreviewFilter("all")
                                                }
                                                searchExpanded = true
                                            }
                                        },
                                    ) {
                                        Icon(
                                            Icons.Rounded.Search,
                                            contentDescription = "搜索文件",
                                            tint = if (searchExpanded || wizard.previewSearch.isNotEmpty()) {
                                                MaterialTheme.colorScheme.primary
                                            } else {
                                                MaterialTheme.colorScheme.onSurfaceVariant
                                            },
                                        )
                                    }
                                }
                                IconButton(onClick = { showSaveTaskDialog = true }) {
                                    Icon(
                                        Icons.Rounded.BookmarkBorder,
                                        contentDescription = "保存任务",
                                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            } else if (wizard.step == WizardStep.RUNNING && uiState.snapshot.keepScreenOn) {
                                KeepScreenOnBadge(
                                    text = "屏幕常亮中",
                                    modifier = Modifier.padding(end = 12.dp),
                                )
                            } else if (wizard.step == WizardStep.RULES) {
                                IconButton(onClick = onCloseWizard) {
                                    Icon(Icons.Rounded.Close, contentDescription = "关闭")
                                }
                            }
                        }
                        if (wizard.step != WizardStep.RUNNING) {
                            LinearProgressIndicator(
                                progress = { stepProgress },
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .height(3.dp),
                                trackColor = MaterialTheme.colorScheme.surfaceContainerHigh,
                            )
                        } else {
                            HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        }
                    }
                }
            },
            bottomBar = {
                Surface(
                    color = MaterialTheme.colorScheme.surface,
                    tonalElevation = 2.dp,
                    shadowElevation = 6.dp,
                ) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .windowInsetsPadding(
                                barAndCutout
                                    .only(WindowInsetsSides.Bottom + WindowInsetsSides.Horizontal)
                                    .union(WindowInsets.ime),
                            )
                            .padding(horizontal = 16.dp, vertical = 12.dp),
                    ) {
                        when (wizard.step) {
                            WizardStep.FOLDERS -> {
                                val peerConnected = wizard.isLocal ||
                                    uiState.snapshot.activeSessions.any { it.deviceId == wizard.peerDeviceId }
                                val ready = wizard.leftDir.isNotBlank() &&
                                    wizard.rightDir.isNotBlank() &&
                                    peerConnected
                                Button(
                                    onClick = { onSetStep(WizardStep.RULES) },
                                    enabled = ready,
                                    shape = RoundedCornerShape(16.dp),
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .height(52.dp),
                                ) {
                                    Text("下一步", style = MaterialTheme.typography.titleSmall)
                                }
                            }

                            WizardStep.RULES -> {
                                Button(
                                    onClick = onPreviewSync,
                                    enabled = !anyJobRunning && uiState.hasAllFilesAccess,
                                    shape = RoundedCornerShape(16.dp),
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .height(52.dp),
                                ) {
                                    Icon(
                                        Icons.AutoMirrored.Rounded.CompareArrows,
                                        contentDescription = null,
                                        modifier = Modifier.size(18.dp),
                                    )
                                    Spacer(Modifier.width(8.dp))
                                    Text("开始对比", style = MaterialTheme.typography.titleSmall)
                                }
                            }

                            WizardStep.PREVIEW -> {
                                val prev = wizard.preview
                                val actionable = prev?.actionableCount ?: 0
                                val needsPermanentConfirm = prev != null &&
                                    prev.deleteCount > 0 &&
                                    (wizard.options.deletion == SyncDeletionMode.PERMANENT ||
                                        (wizard.options.deletion == SyncDeletionMode.RECYCLE &&
                                            prev.localDeleteCount > 0))
                                if (wizard.previewLoading) {
                                    OutlinedButton(
                                        onClick = {
                                            onCancelPreview()
                                            onSetStep(WizardStep.RULES)
                                        },
                                        shape = RoundedCornerShape(16.dp),
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .height(52.dp),
                                    ) {
                                        Text("取消对比", color = MaterialTheme.colorScheme.error)
                                    }
                                } else if (prev != null && actionable > 0) {
                                    val startEnabled = !anyJobRunning &&
                                        !wizard.previewMutating &&
                                        !wizard.startingSync
                                    Button(
                                        onClick = {
                                            if (needsPermanentConfirm) confirmPermanentDelete = true
                                            else onExecuteSync()
                                        },
                                        enabled = startEnabled,
                                        colors = if (needsPermanentConfirm) {
                                            ButtonDefaults.buttonColors(
                                                containerColor = MaterialTheme.colorScheme.error,
                                                contentColor = MaterialTheme.colorScheme.onError,
                                            )
                                        } else {
                                            ButtonDefaults.buttonColors()
                                        },
                                        shape = RoundedCornerShape(16.dp),
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .height(52.dp),
                                    ) {
                                        if (wizard.startingSync || wizard.previewMutating) {
                                            CircularProgressIndicator(
                                                modifier = Modifier.size(18.dp),
                                                strokeWidth = 2.dp,
                                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                            )
                                            Spacer(Modifier.width(8.dp))
                                            Text(
                                                text = if (wizard.startingSync) "正在启动同步…" else "正在更新清单…",
                                                style = MaterialTheme.typography.titleSmall,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        } else {
                                            Icon(Icons.Rounded.PlayArrow, contentDescription = null, modifier = Modifier.size(20.dp))
                                            Spacer(Modifier.width(6.dp))
                                            Text(
                                                text = if (prev.conflictCount > 0) {
                                                    "跳过冲突并开始同步 ($actionable 项)"
                                                } else {
                                                    "开始同步 ($actionable 项)"
                                                },
                                                style = MaterialTheme.typography.titleSmall,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                    }
                                } else {
                                    FilledTonalButton(
                                        onClick = { onSetStep(WizardStep.RULES) },
                                        shape = RoundedCornerShape(16.dp),
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .height(52.dp),
                                    ) {
                                        Text("返回修改规则", style = MaterialTheme.typography.titleSmall)
                                    }
                                }
                            }

                            WizardStep.RUNNING -> {
                                if (wizardJobRunning) {
                                    OutlinedButton(
                                        onClick = onCancelJob,
                                        shape = RoundedCornerShape(16.dp),
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .height(52.dp),
                                    ) {
                                        Text("取消同步", color = MaterialTheme.colorScheme.error)
                                    }
                                } else {
                                    Row(
                                        modifier = Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                                    ) {
                                        OutlinedButton(
                                            onClick = { showSaveTaskDialog = true },
                                            shape = RoundedCornerShape(16.dp),
                                            modifier = Modifier.height(52.dp),
                                            contentPadding = PaddingValues(horizontal = 16.dp),
                                        ) {
                                            Icon(Icons.Rounded.BookmarkBorder, contentDescription = null, modifier = Modifier.size(18.dp))
                                            Spacer(Modifier.width(6.dp))
                                            Text("保存任务", maxLines = 1, softWrap = false)
                                        }
                                        Button(
                                            onClick = onCloseWizard,
                                            shape = RoundedCornerShape(16.dp),
                                            modifier = Modifier
                                                .weight(1f)
                                                .height(52.dp),
                                        ) {
                                            Text("完成", style = MaterialTheme.typography.titleSmall)
                                        }
                                    }
                                }
                            }

                            WizardStep.HOME -> {}
                        }
                    }
                }
            },
        ) { innerPadding ->
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(innerPadding)
                    .windowInsetsPadding(barAndCutout.only(WindowInsetsSides.Horizontal)),
            ) {
                AnimatedContent(
                    targetState = wizard.step,
                    transitionSpec = { fadeIn() togetherWith fadeOut() },
                    label = "wizard_step_content",
                ) { step ->
                    when (step) {
                        WizardStep.FOLDERS -> WizardFoldersBody(
                            wizard = wizard,
                            snapshot = uiState.snapshot,
                            onSetTargetLocal = onSetTargetLocal,
                            onSelectPeer = onSelectPeer,
                            onRefreshNetwork = onRefreshNetwork,
                            onConnectDiscovered = onConnectDiscovered,
                            onConnectTrusted = onConnectTrusted,
                            onConnectManual = onConnectManual,
                            onCancelOutgoing = onCancelOutgoing,
                            onPickLeft = { onOpenBrowser(BrowserTarget.WIZARD_LEFT_DIR) },
                            onPickRight = { onOpenBrowser(BrowserTarget.WIZARD_RIGHT_DIR) },
                            onSwapLocal = onSwapLocalDirs,
                        )

                        WizardStep.RULES -> {
                            WizardRulesBody(
                                wizard = wizard,
                                peerReadOnly = remoteReadOnly,
                                onUpdateOptions = onUpdateOptions,
                                onOpenAdvanced = onOpenAdvanced,
                            )
                        }

                        WizardStep.PREVIEW -> WizardPreviewBody(
                            wizard = wizard,
                            peerReadOnly = remoteReadOnly,
                            previewStatus = uiState.snapshot.previewStatus,
                            searchExpanded = searchExpanded,
                            onSetFilter = onSetPreviewFilter,
                            onSetSearch = onSetPreviewSearch,
                            onLoadMore = onLoadMorePreview,
                            onRetryCompare = onPreviewSync,
                            onResolveAllConflicts = onResolveAllConflicts,
                            onTapItem = { editingItem = it },
                        )

                        WizardStep.RUNNING -> WizardRunningBody(
                            job = activeJob,
                            onRetryCompare = onPreviewSync,
                        )

                        WizardStep.HOME -> {}
                    }
                }
            }
        }
    }

    // Native Material 3 ModalBottomSheet for per-file action override (smooth, thumb-friendly!)
    if (wizard.step == WizardStep.PREVIEW && wizard.preview != null) {
        editingItem?.let { item ->
            val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
            val leftName = if (wizard.isLocal) "左侧" else "手机"
            val rightName = if (wizard.isLocal) "右侧" else "对方"
            val leftLeaf = remember(wizard.leftDir, leftName) {
                File(wizard.leftDir).name.ifBlank { FormatUtils.formatDisplayPath(wizard.leftDir).ifBlank { leftName } }
            }
            val rightLeaf = remember(wizard.rightDir, rightName) {
                File(wizard.rightDir).name.ifBlank { FormatUtils.formatDisplayPath(wizard.rightDir).ifBlank { rightName } }
            }
            val leaf = item.relPath.substringAfterLast('/')
            val parent = item.relPath.substringBeforeLast('/', "")
            val colors = LocalSfsColors.current

            ModalBottomSheet(
                onDismissRequest = { editingItem = null },
                sheetState = sheetState,
                shape = RoundedCornerShape(topStart = 24.dp, topEnd = 24.dp),
                containerColor = MaterialTheme.colorScheme.surface,
            ) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .verticalScroll(rememberScrollState())
                        .padding(horizontal = 20.dp)
                        .padding(bottom = 28.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(
                        text = leaf,
                        style = MaterialTheme.typography.titleMedium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (parent.isNotEmpty()) {
                        Text(
                            text = parent,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    item.conflictReason?.let { reason ->
                        StatusPill(
                            text = reason,
                            containerColor = colors.warningBg,
                            contentColor = colors.warningFg,
                        )
                    }
                    if (remoteReadOnly) {
                        StatusPill(
                            text = "对方已开启只读模式，无法修改或删除对方文件",
                            containerColor = colors.infoBg,
                            contentColor = colors.infoFg,
                        )
                    }

                    Spacer(Modifier.height(4.dp))
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    Spacer(Modifier.height(2.dp))

                    if (!remoteReadOnly && item.isDir && item.localExists && !item.remoteExists) {
                        SheetActionRow(
                            icon = Icons.Rounded.CreateNewFolder,
                            tint = colors.infoFg,
                            title = "在${rightName}新建此文件夹",
                            subtitle = "目标目录：$rightLeaf",
                            selected = item.action == "mkdir-remote",
                            onClick = {
                                onOverrideItem(item.relPath, "mkdir-remote")
                                editingItem = null
                            },
                        )
                    }
                    if (item.isDir && item.remoteExists && !item.localExists) {
                        SheetActionRow(
                            icon = Icons.Rounded.CreateNewFolder,
                            tint = colors.infoFg,
                            title = "在${leftName}新建此文件夹",
                            subtitle = "目标目录：$leftLeaf",
                            selected = item.action == "mkdir-local",
                            onClick = {
                                onOverrideItem(item.relPath, "mkdir-local")
                                editingItem = null
                            },
                        )
                    }
                    if (!remoteReadOnly && !item.isDir && item.localExists) {
                        SheetActionRow(
                            icon = Icons.Rounded.ArrowUpward,
                            tint = MaterialTheme.colorScheme.primary,
                            title = "使用${leftName}覆盖${rightName}",
                            subtitle = "从「$leftLeaf」复制到「$rightLeaf」  ${FormatUtils.formatBytes(item.localSize)}",
                            selected = item.action == "upload",
                            onClick = {
                                onOverrideItem(item.relPath, "upload")
                                editingItem = null
                            },
                        )
                    }
                    if (!item.isDir && item.remoteExists) {
                        SheetActionRow(
                            icon = Icons.Rounded.ArrowDownward,
                            tint = colors.successFg,
                            title = "使用${rightName}覆盖${leftName}",
                            subtitle = "从「$rightLeaf」复制到「$leftLeaf」  ${FormatUtils.formatBytes(item.remoteSize)}",
                            selected = item.action == "download",
                            onClick = {
                                onOverrideItem(item.relPath, "download")
                                editingItem = null
                            },
                        )
                    }
                    if (item.localExists && !item.remoteExists) {
                        SheetActionRow(
                            icon = Icons.Rounded.DeleteOutline,
                            tint = colors.dangerFg,
                            title = "删除${leftName}此项",
                            subtitle = "位于「$leftLeaf」  ${if (item.isDir) "空文件夹" else FormatUtils.formatBytes(item.localSize)}",
                            selected = item.action == "delete-local",
                            onClick = {
                                onOverrideItem(item.relPath, "delete-local")
                                editingItem = null
                            },
                        )
                    }
                    if (!remoteReadOnly && item.remoteExists && !item.localExists) {
                        SheetActionRow(
                            icon = Icons.Rounded.DeleteOutline,
                            tint = colors.dangerFg,
                            title = "删除${rightName}此项",
                            subtitle = "位于「$rightLeaf」  ${if (item.isDir) "空文件夹" else FormatUtils.formatBytes(item.remoteSize)}",
                            selected = item.action == "delete-remote",
                            onClick = {
                                onOverrideItem(item.relPath, "delete-remote")
                                editingItem = null
                            },
                        )
                    }
                    SheetActionRow(
                        icon = Icons.Rounded.Block,
                        tint = colors.mutedText,
                        title = "本次跳过不处理",
                        subtitle = "保持两侧原样",
                        selected = item.action == "skip",
                        onClick = {
                            onOverrideItem(item.relPath, "skip")
                            editingItem = null
                        },
                    )
                }
            }
        }
    }

    if (showSaveTaskDialog) {
        val defaultName = remember(wizard.taskName, wizard.leftDir) {
            wizard.taskName.ifBlank {
                val leaf = File(wizard.leftDir).name.ifBlank { "文件夹" }
                if (wizard.isLocal) "$leaf 本机同步" else "$leaf 同步"
            }
        }
        var input by remember(defaultName) { mutableStateOf(defaultName) }
        AlertDialog(
            onDismissRequest = { showSaveTaskDialog = false },
            title = { Text(if (wizard.taskId.isBlank()) "保存为常用任务" else "更新任务名称") },
            text = {
                OutlinedTextField(
                    value = input,
                    onValueChange = { input = it },
                    singleLine = true,
                    shape = RoundedCornerShape(12.dp),
                    placeholder = { Text("例如：相册备份") },
                    modifier = Modifier.fillMaxWidth(),
                )
            },
            confirmButton = {
                Button(
                    onClick = {
                        onSaveTask(input)
                        showSaveTaskDialog = false
                    },
                    enabled = input.trim().isNotEmpty(),
                ) { Text("保存") }
            },
            dismissButton = {
                TextButton(onClick = { showSaveTaskDialog = false }) { Text("取消") }
            },
        )
    }

    if (confirmPermanentDelete && wizard.step == WizardStep.PREVIEW && wizard.preview != null) {
        val prev = wizard.preview
        val isRecycleWithLocal = wizard.options.deletion == SyncDeletionMode.RECYCLE
        AlertDialog(
            onDismissRequest = { confirmPermanentDelete = false },
            title = { Text("确认删除并同步？") },
            text = {
                Text(
                    if (isRecycleWithLocal) {
                        "手机端无法移入文件管理的回收站，本次将直接删除手机上的 ${prev.localDeleteCount} 项且无法恢复（远程清理项会移入对方回收站；如需保留可改用「保留历史版本」）。确定继续吗？"
                    } else {
                        "本次同步将永久删除 ${prev.deleteCount} 项且无法恢复。确定继续吗？"
                    },
                )
            },
            confirmButton = {
                Button(
                    onClick = {
                        confirmPermanentDelete = false
                        onExecuteSync()
                    },
                    enabled = !anyJobRunning && !wizard.previewMutating && !wizard.startingSync,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                ) { Text("确认继续") }
            },
            dismissButton = {
                TextButton(onClick = { confirmPermanentDelete = false }) { Text("取消") }
            },
        )
    }
}

@Composable
private fun SheetActionRow(
    icon: ImageVector,
    tint: Color,
    title: String,
    subtitle: String,
    selected: Boolean,
    onClick: () -> Unit,
) {
    Surface(
        shape = RoundedCornerShape(14.dp),
        color = if (selected) MaterialTheme.colorScheme.primaryContainer.copy(alpha = 0.45f)
        else Color.Transparent,
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(14.dp))
            .clickable(onClick = onClick),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(38.dp)
                    .clip(RoundedCornerShape(10.dp))
                    .background(tint.copy(alpha = 0.14f)),
                contentAlignment = Alignment.Center,
            ) {
                Icon(icon, contentDescription = null, tint = tint, modifier = Modifier.size(20.dp))
            }
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = title,
                    style = MaterialTheme.typography.bodyMedium,
                    fontWeight = FontWeight.Medium,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    text = subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (selected) {
                Icon(
                    Icons.Rounded.CheckCircle,
                    contentDescription = "当前选中",
                    tint = MaterialTheme.colorScheme.primary,
                    modifier = Modifier.size(20.dp),
                )
            }
        }
    }
}

// --- Step 1 Body: Paired Folder Card ---

@Composable
private fun WizardFoldersBody(
    wizard: SyncWizardState,
    snapshot: Snapshot,
    onSetTargetLocal: (Boolean) -> Unit,
    onSelectPeer: (String) -> Unit,
    onRefreshNetwork: () -> Unit,
    onConnectDiscovered: (String) -> Unit,
    onConnectTrusted: (String) -> Unit,
    onConnectManual: (String) -> Unit,
    onCancelOutgoing: () -> Unit,
    onPickLeft: () -> Unit,
    onPickRight: () -> Unit,
    onSwapLocal: () -> Unit,
) {
    val sessions = snapshot.activeSessions
    val boundPeerConnected = wizard.isLocal || sessions.any { it.deviceId == wizard.peerDeviceId }
    var showConnectPanel by remember { mutableStateOf(false) }
    var prevSessionCount by remember { mutableStateOf(sessions.size) }
    var manualAddr by remember { mutableStateOf("") }
    val colors = LocalSfsColors.current
    val keyboard = LocalSoftwareKeyboardController.current
    val focusManager = LocalFocusManager.current

    LaunchedEffect(sessions.size) {
        if (sessions.size > prevSessionCount) {
            showConnectPanel = false
        }
        prevSessionCount = sessions.size
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        SfsSegmentedPill(
            options = listOf("本机文件夹", "联机设备"),
            selectedIndex = if (wizard.isLocal) 0 else 1,
            onSelect = { idx -> onSetTargetLocal(idx == 0) },
        )

        if (!wizard.isLocal) {
            if (sessions.isNotEmpty()) {
                LazyRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    items(sessions, key = { it.deviceId }) { sess ->
                        val selected = sess.deviceId == wizard.peerDeviceId
                        Surface(
                            shape = RoundedCornerShape(999.dp),
                            color = if (selected) MaterialTheme.colorScheme.primary
                            else MaterialTheme.colorScheme.surface,
                            border = if (selected) null else BorderStroke(0.75.dp, colors.cardBorder),
                            modifier = Modifier
                                .clip(RoundedCornerShape(999.dp))
                                .clickable { onSelectPeer(sess.deviceId) },
                        ) {
                            Row(
                                modifier = Modifier.padding(horizontal = 12.dp, vertical = 7.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Icon(
                                    deviceIconFor(sess.os, sess.form),
                                    contentDescription = null,
                                    tint = if (selected) MaterialTheme.colorScheme.onPrimary
                                    else MaterialTheme.colorScheme.onSurfaceVariant,
                                    modifier = Modifier.size(15.dp),
                                )
                                Text(
                                    text = sess.deviceName,
                                    style = MaterialTheme.typography.labelLarge,
                                    color = if (selected) MaterialTheme.colorScheme.onPrimary
                                    else MaterialTheme.colorScheme.onSurface,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                    item(key = "add_peer_btn") {
                        Surface(
                            shape = RoundedCornerShape(999.dp),
                            color = if (showConnectPanel) MaterialTheme.colorScheme.primaryContainer
                            else MaterialTheme.colorScheme.surfaceContainerLow,
                            modifier = Modifier
                                .clip(RoundedCornerShape(999.dp))
                                .clickable { showConnectPanel = !showConnectPanel },
                        ) {
                            Row(
                                modifier = Modifier.padding(horizontal = 11.dp, vertical = 7.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(4.dp),
                            ) {
                                Icon(
                                    if (showConnectPanel) Icons.Rounded.Close else Icons.Rounded.Add,
                                    contentDescription = null,
                                    tint = MaterialTheme.colorScheme.primary,
                                    modifier = Modifier.size(15.dp),
                                )
                                Text(
                                    text = if (showConnectPanel) "收起" else "连接其他设备",
                                    style = MaterialTheme.typography.labelMedium,
                                    color = MaterialTheme.colorScheme.primary,
                                    maxLines = 1,
                                    softWrap = false,
                                )
                            }
                        }
                    }
                }
            }

            // Inline live pairing card when connecting right inside the Wizard!
            snapshot.outgoingConnect?.let { outgoing ->
                SfsCard(
                    borderColor = MaterialTheme.colorScheme.primary.copy(alpha = 0.35f),
                    contentPadding = PaddingValues(16.dp),
                ) {
                    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            CircularProgressIndicator(modifier = Modifier.size(18.dp), strokeWidth = 2.2.dp)
                            Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                Text(
                                    text = "正在连接 ${outgoing.peerName ?: outgoing.targetLabel}",
                                    style = MaterialTheme.typography.titleSmall,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Text(
                                    text = when {
                                        outgoing.sasDigits != null && outgoing.rePair ->
                                            "对方需要重新确认本次联机，请在对方设备上核对验证码并允许连接"
                                        outgoing.sasDigits != null ->
                                            "请在对方设备上确认配对并核对验证码"
                                        else -> "正在建立安全连接…"
                                    },
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                            TextButton(
                                onClick = onCancelOutgoing,
                                contentPadding = PaddingValues(horizontal = 8.dp, vertical = 4.dp),
                            ) {
                                Text("取消", color = colors.dangerFg)
                            }
                        }
                        if (outgoing.sasDigits != null) {
                            SasCodeVisual(
                                digits = outgoing.sasDigits,
                                colors = outgoing.sasColors ?: emptyList(),
                            )
                        }
                    }
                }
            }

            // Inline Connect Panel: visible whenever the bound peer isn't connected yet, or toggled open
            if (!boundPeerConnected || showConnectPanel) {
                val connectedIds = remember(sessions) { sessions.map { it.deviceId }.toSet() }
                val nearbyPeers = remember(snapshot.discoveredPeers, connectedIds) {
                    snapshot.discoveredPeers.filter { it.deviceId !in connectedIds }
                }
                val nearbyIds = remember(nearbyPeers) { nearbyPeers.map { it.deviceId }.toSet() }
                val offlineTrusted = remember(snapshot.trustedPeers, connectedIds, nearbyIds) {
                    snapshot.trustedPeers.filter {
                        it.deviceId !in connectedIds && it.deviceId !in nearbyIds
                    }
                }
                val connectingBusy = snapshot.outgoingConnect != null

                SfsCard(contentPadding = PaddingValues(14.dp)) {
                    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text(
                                text = if (sessions.isEmpty()) "选择或连接设备" else "连接其他设备",
                                style = MaterialTheme.typography.titleSmall,
                            )
                            TextButton(
                                onClick = onRefreshNetwork,
                                contentPadding = PaddingValues(horizontal = 8.dp, vertical = 2.dp),
                            ) {
                                Icon(Icons.Rounded.Refresh, contentDescription = null, modifier = Modifier.size(16.dp))
                                Spacer(Modifier.width(4.dp))
                                Text("刷新", style = MaterialTheme.typography.labelMedium)
                            }
                        }

                        if (nearbyPeers.isEmpty() && offlineTrusted.isEmpty()) {
                            Text(
                                text = "暂未发现同一 Wi-Fi 下的其他设备，请确认对方已打开 ShadowFileSync，或在下方输入地址连接。",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        } else {
                            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                nearbyPeers.forEach { peer ->
                                    Surface(
                                        shape = RoundedCornerShape(12.dp),
                                        color = MaterialTheme.colorScheme.surfaceContainerLow,
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Row(
                                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                                        ) {
                                            DeviceAvatar(os = peer.os, form = peer.form, size = 34.dp)
                                            Column(
                                                modifier = Modifier.weight(1f),
                                                verticalArrangement = Arrangement.spacedBy(1.dp),
                                            ) {
                                                Row(
                                                    verticalAlignment = Alignment.CenterVertically,
                                                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                                                ) {
                                                    Text(
                                                        text = peer.deviceName,
                                                        style = MaterialTheme.typography.bodyMedium,
                                                        fontWeight = FontWeight.Medium,
                                                        maxLines = 1,
                                                        overflow = TextOverflow.Ellipsis,
                                                        modifier = Modifier.weight(1f, fill = false),
                                                    )
                                                    if (peer.trusted) {
                                                        StatusPill(
                                                            text = "已信任",
                                                            containerColor = colors.successBg,
                                                            contentColor = colors.successFg,
                                                        )
                                                    }
                                                }
                                                Text(
                                                    text = "${peer.os}   ${peer.addr}",
                                                    style = MaterialTheme.typography.labelSmall.tabular(),
                                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                                    maxLines = 1,
                                                    overflow = TextOverflow.Ellipsis,
                                                )
                                            }
                                            FilledTonalButton(
                                                enabled = !connectingBusy,
                                                onClick = { onConnectDiscovered(peer.deviceId) },
                                                shape = RoundedCornerShape(10.dp),
                                                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                            ) {
                                                Text("连接", style = MaterialTheme.typography.labelMedium)
                                            }
                                        }
                                    }
                                }
                                offlineTrusted.forEach { peer ->
                                    Surface(
                                        shape = RoundedCornerShape(12.dp),
                                        color = MaterialTheme.colorScheme.surfaceContainerLow,
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Row(
                                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                                        ) {
                                            DeviceAvatar(
                                                os = peer.os,
                                                form = peer.form,
                                                size = 34.dp,
                                                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                                containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
                                            )
                                            Column(
                                                modifier = Modifier.weight(1f),
                                                verticalArrangement = Arrangement.spacedBy(1.dp),
                                            ) {
                                                Text(
                                                    text = peer.name,
                                                    style = MaterialTheme.typography.bodyMedium,
                                                    fontWeight = FontWeight.Medium,
                                                    maxLines = 1,
                                                    overflow = TextOverflow.Ellipsis,
                                                )
                                                Text(
                                                    text = peer.lastAddr.ifBlank { "已信任设备" },
                                                    style = MaterialTheme.typography.labelSmall.tabular(),
                                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                                    maxLines = 1,
                                                    overflow = TextOverflow.Ellipsis,
                                                )
                                            }
                                            OutlinedButton(
                                                enabled = !connectingBusy,
                                                onClick = { onConnectTrusted(peer.deviceId) },
                                                shape = RoundedCornerShape(10.dp),
                                                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                            ) {
                                                Text("重连", style = MaterialTheme.typography.labelMedium)
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.7f))

                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            val submitManual = {
                                val target = manualAddr.trim()
                                if (target.isNotEmpty() && !connectingBusy) {
                                    keyboard?.hide()
                                    focusManager.clearFocus()
                                    manualAddr = ""
                                    onConnectManual(target)
                                }
                            }
                            OutlinedTextField(
                                value = manualAddr,
                                onValueChange = { manualAddr = it },
                                singleLine = true,
                                enabled = !connectingBusy,
                                placeholder = {
                                    Text(
                                        "192.168.1.100 或 IP:端口",
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                },
                                leadingIcon = {
                                    Icon(Icons.Rounded.Link, contentDescription = null, modifier = Modifier.size(18.dp))
                                },
                                keyboardOptions = KeyboardOptions(
                                    keyboardType = KeyboardType.Uri,
                                    imeAction = ImeAction.Go,
                                ),
                                keyboardActions = KeyboardActions(onGo = { submitManual() }),
                                shape = RoundedCornerShape(12.dp),
                                modifier = Modifier.weight(1f),
                            )
                            Button(
                                enabled = manualAddr.isNotBlank() && !connectingBusy,
                                onClick = submitManual,
                                shape = RoundedCornerShape(12.dp),
                                contentPadding = PaddingValues(horizontal = 14.dp, vertical = 14.dp),
                            ) {
                                Text("连接", maxLines = 1, softWrap = false)
                            }
                        }
                    }
                }
            }
        }

        // Unified Paired Folder Card
        Surface(
            shape = RoundedCornerShape(18.dp),
            color = MaterialTheme.colorScheme.surface,
            border = BorderStroke(0.75.dp, LocalSfsColors.current.cardBorder),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column {
                PairedFolderRow(
                    roleLabel = if (wizard.isLocal) "左侧文件夹" else "手机文件夹",
                    path = wizard.leftDir,
                    placeholder = "点击选择手机文件夹",
                    enabled = true,
                    onClick = onPickLeft,
                )

                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 18.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    if (wizard.isLocal) {
                        Surface(
                            shape = RoundedCornerShape(999.dp),
                            color = MaterialTheme.colorScheme.surfaceContainerHigh,
                            border = BorderStroke(1.dp, LocalSfsColors.current.cardBorder),
                            modifier = Modifier
                                .clip(RoundedCornerShape(999.dp))
                                .clickable(
                                    enabled = wizard.leftDir.isNotBlank() || wizard.rightDir.isNotBlank(),
                                    onClick = onSwapLocal,
                                ),
                        ) {
                            Row(
                                modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(4.dp),
                            ) {
                                Icon(
                                    Icons.Rounded.SwapVert,
                                    contentDescription = "交换两侧",
                                    tint = MaterialTheme.colorScheme.primary,
                                    modifier = Modifier.size(16.dp),
                                )
                                Text(
                                    text = "交换",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.primary,
                                    fontWeight = FontWeight.SemiBold,
                                )
                            }
                        }
                    }
                }

                PairedFolderRow(
                    roleLabel = if (wizard.isLocal) "右侧文件夹" else "${wizard.peerDeviceName.ifBlank { "对方" }}文件夹",
                    path = wizard.rightDir,
                    placeholder = if (wizard.isLocal) "点击选择第二个文件夹" else "点击选择对方文件夹",
                    enabled = boundPeerConnected,
                    onClick = onPickRight,
                )
            }
        }
    }
}

@Composable
private fun PairedFolderRow(
    roleLabel: String,
    path: String,
    placeholder: String,
    enabled: Boolean,
    onClick: () -> Unit,
) {
    val colors = LocalSfsColors.current
    val displayFull = remember(path) { FormatUtils.formatDisplayPath(path) }
    val leafName = remember(displayFull) {
        displayFull.trimEnd('/').substringAfterLast('/').ifBlank { displayFull }
    }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 18.dp, vertical = 18.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Box(
            modifier = Modifier
                .size(44.dp)
                .clip(RoundedCornerShape(14.dp))
                .background(MaterialTheme.colorScheme.primaryContainer.copy(alpha = if (enabled) 1f else 0.45f)),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                Icons.Rounded.Folder,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.primary,
                modifier = Modifier.size(22.dp),
            )
        }
        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                text = roleLabel,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Text(
                text = if (displayFull.isBlank()) placeholder else leafName,
                style = MaterialTheme.typography.titleSmall,
                color = if (displayFull.isBlank()) colors.mutedText else MaterialTheme.colorScheme.onSurface,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            if (displayFull.isNotBlank() && displayFull != leafName) {
                Text(
                    text = displayFull,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        Icon(
            Icons.AutoMirrored.Rounded.KeyboardArrowRight,
            contentDescription = "选择",
            tint = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

// --- Step 2 Body: Clean Mode Selection + Quiet Advanced Row ---

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun WizardRulesBody(
    wizard: SyncWizardState,
    peerReadOnly: Boolean,
    onUpdateOptions: ((SyncOptionsConfig) -> SyncOptionsConfig) -> Unit,
    onOpenAdvanced: () -> Unit,
) {
    val opts = wizard.options
    val family = when (opts.mode) {
        SyncMode.TWO_WAY -> PrimaryModeFamily.TWO_WAY
        SyncMode.MIRROR_UPLOAD, SyncMode.MIRROR_DOWNLOAD -> PrimaryModeFamily.MIRROR
        SyncMode.UPDATE_UPLOAD, SyncMode.UPDATE_DOWNLOAD -> PrimaryModeFamily.UPDATE
    }
    val leftToRight = opts.mode in setOf(SyncMode.MIRROR_UPLOAD, SyncMode.UPDATE_UPLOAD)

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 18.dp, vertical = 18.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        PrimaryModeFamily.entries.forEach { item ->
            val selected = family == item
            val disabled = peerReadOnly && item == PrimaryModeFamily.TWO_WAY
            Surface(
                shape = RoundedCornerShape(20.dp),
                color = if (selected) MaterialTheme.colorScheme.primaryContainer.copy(alpha = 0.32f)
                else MaterialTheme.colorScheme.surface,
                border = BorderStroke(
                    width = if (selected) 1.5.dp else 1.dp,
                    color = if (selected) MaterialTheme.colorScheme.primary
                    else LocalSfsColors.current.cardBorder,
                ),
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(20.dp))
                    .clickable(enabled = !disabled) {
                        val nextMode = when (item) {
                            PrimaryModeFamily.TWO_WAY -> SyncMode.TWO_WAY
                            PrimaryModeFamily.MIRROR -> when {
                                peerReadOnly -> SyncMode.MIRROR_DOWNLOAD
                                family == PrimaryModeFamily.TWO_WAY -> SyncMode.MIRROR_UPLOAD
                                leftToRight -> SyncMode.MIRROR_UPLOAD
                                else -> SyncMode.MIRROR_DOWNLOAD
                            }
                            PrimaryModeFamily.UPDATE -> when {
                                peerReadOnly -> SyncMode.UPDATE_DOWNLOAD
                                family == PrimaryModeFamily.TWO_WAY -> SyncMode.UPDATE_UPLOAD
                                leftToRight -> SyncMode.UPDATE_UPLOAD
                                else -> SyncMode.UPDATE_DOWNLOAD
                            }
                        }
                        onUpdateOptions { it.copy(mode = nextMode) }
                    },
            ) {
                Row(
                    modifier = Modifier.padding(horizontal = 16.dp, vertical = 16.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(14.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .size(42.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .background(
                                if (selected) MaterialTheme.colorScheme.primary
                                else MaterialTheme.colorScheme.surfaceContainerHigh,
                            ),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            item.icon,
                            contentDescription = null,
                            tint = if (selected) MaterialTheme.colorScheme.onPrimary
                            else MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.size(21.dp),
                        )
                    }
                    Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            text = item.title,
                            style = MaterialTheme.typography.titleSmall,
                            color = if (disabled) LocalSfsColors.current.mutedText
                            else MaterialTheme.colorScheme.onSurface,
                        )
                        Text(
                            text = if (disabled) "对方开启了只读模式，无法双向写入" else item.desc,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    if (selected) {
                        Icon(
                            Icons.Rounded.CheckCircle,
                            contentDescription = "已选中",
                            tint = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.size(20.dp),
                        )
                    }
                }
            }
        }

        if (family != PrimaryModeFamily.TWO_WAY) {
            val colors = LocalSfsColors.current
            val leftPath = FormatUtils.formatDisplayPath(wizard.leftDir)
            val rightPath = FormatUtils.formatDisplayPath(wizard.rightDir)
            val leftLeaf = File(wizard.leftDir).name.ifBlank { leftPath.ifBlank { "左侧文件夹" } }
            val rightLeaf = File(wizard.rightDir).name.ifBlank { rightPath.ifBlank { "右侧文件夹" } }
            val leftSideTag = if (wizard.isLocal) "左侧" else "本机"
            val rightSideTag = if (wizard.isLocal) "右侧" else wizard.peerDeviceName.ifBlank { "对方设备" }

            val sourceLeaf = if (leftToRight) leftLeaf else rightLeaf
            val sourcePath = if (leftToRight) leftPath else rightPath
            val sourceTag = if (leftToRight) leftSideTag else rightSideTag
            val targetLeaf = if (leftToRight) rightLeaf else leftLeaf
            val targetPath = if (leftToRight) rightPath else leftPath
            val targetTag = if (leftToRight) rightSideTag else leftSideTag

            SfsCard(contentPadding = PaddingValues(16.dp)) {
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Text(
                            text = "同步方向",
                            style = MaterialTheme.typography.titleSmall,
                            fontWeight = FontWeight.SemiBold,
                        )
                        FilledTonalButton(
                            enabled = !peerReadOnly || leftToRight,
                            onClick = {
                                val next = when (family) {
                                    PrimaryModeFamily.MIRROR ->
                                        if (leftToRight) SyncMode.MIRROR_DOWNLOAD else SyncMode.MIRROR_UPLOAD
                                    PrimaryModeFamily.UPDATE ->
                                        if (leftToRight) SyncMode.UPDATE_DOWNLOAD else SyncMode.UPDATE_UPLOAD
                                    PrimaryModeFamily.TWO_WAY -> SyncMode.TWO_WAY
                                }
                                onUpdateOptions { it.copy(mode = next) }
                            },
                            shape = RoundedCornerShape(12.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 7.dp),
                        ) {
                            Icon(
                                Icons.Rounded.SwapVert,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                            )
                            Spacer(Modifier.width(4.dp))
                            Text("切换方向", maxLines = 1, softWrap = false)
                        }
                    }

                    Surface(
                        shape = RoundedCornerShape(14.dp),
                        color = MaterialTheme.colorScheme.surfaceContainerLow,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 11.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            DirectionEndpointRow(
                                roleText = "来源",
                                roleBg = MaterialTheme.colorScheme.primaryContainer,
                                roleFg = MaterialTheme.colorScheme.primary,
                                folderName = sourceLeaf,
                                sideTag = sourceTag,
                                displayPath = sourcePath,
                            )
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Box(
                                    modifier = Modifier.width(42.dp),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        Icons.Rounded.ArrowDownward,
                                        contentDescription = null,
                                        tint = MaterialTheme.colorScheme.primary,
                                        modifier = Modifier.size(15.dp),
                                    )
                                }
                                HorizontalDivider(
                                    modifier = Modifier.weight(1f),
                                    thickness = 0.75.dp,
                                    color = MaterialTheme.colorScheme.outlineVariant,
                                )
                            }
                            DirectionEndpointRow(
                                roleText = "目标",
                                roleBg = colors.successBg,
                                roleFg = colors.successFg,
                                folderName = targetLeaf,
                                sideTag = targetTag,
                                displayPath = targetPath,
                            )
                        }
                    }

                    if (peerReadOnly) {
                        Text(
                            text = "对方「${wizard.peerDeviceName.ifBlank { "远程设备" }}」已开启只读模式，请在对方设备上关闭只读后再将「$rightLeaf」设为同步目标。",
                            style = MaterialTheme.typography.bodySmall,
                            color = colors.warningFg,
                        )
                    }
                }
            }
        }

        Spacer(Modifier.height(4.dp))
        SfsCard(
            modifier = Modifier
                .clip(RoundedCornerShape(20.dp))
                .clickable(onClick = onOpenAdvanced),
            contentPadding = PaddingValues(16.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(40.dp)
                        .clip(RoundedCornerShape(12.dp))
                        .background(MaterialTheme.colorScheme.surfaceContainerHigh),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        Icons.Rounded.Tune,
                        contentDescription = null,
                        tint = MaterialTheme.colorScheme.primary,
                        modifier = Modifier.size(20.dp),
                    )
                }
                Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(text = "高级设置", style = MaterialTheme.typography.titleSmall)
                    Text(
                        text = opts.shortSummary(),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                Icon(
                    Icons.AutoMirrored.Rounded.KeyboardArrowRight,
                    contentDescription = "打开高级设置",
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

@Composable
private fun DirectionEndpointRow(
    roleText: String,
    roleBg: Color,
    roleFg: Color,
    folderName: String,
    sideTag: String,
    displayPath: String,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Surface(
            shape = RoundedCornerShape(8.dp),
            color = roleBg,
            modifier = Modifier.width(42.dp),
        ) {
            Box(
                modifier = Modifier.padding(vertical = 4.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = roleText,
                    style = MaterialTheme.typography.labelSmall.copy(
                        platformStyle = PlatformTextStyle(includeFontPadding = false),
                    ),
                    fontWeight = FontWeight.SemiBold,
                    color = roleFg,
                    maxLines = 1,
                    softWrap = false,
                )
            }
        }
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(1.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Text(
                    text = folderName,
                    style = MaterialTheme.typography.bodyMedium,
                    fontWeight = FontWeight.SemiBold,
                    color = MaterialTheme.colorScheme.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                Surface(
                    shape = RoundedCornerShape(6.dp),
                    color = MaterialTheme.colorScheme.surfaceContainerHigh,
                ) {
                    Text(
                        text = sideTag,
                        style = MaterialTheme.typography.labelSmall.copy(
                            platformStyle = PlatformTextStyle(includeFontPadding = false),
                        ),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        softWrap = false,
                        modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
                    )
                }
            }
            if (displayPath.isNotEmpty()) {
                Text(
                    text = displayPath,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

// --- Step 3 Body: Full-Viewport Virtualized File List (Feels 100% Loaded!) ---

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun WizardPreviewBody(
    wizard: SyncWizardState,
    peerReadOnly: Boolean,
    previewStatus: PreviewStatus?,
    searchExpanded: Boolean,
    onSetFilter: (String) -> Unit,
    onSetSearch: (String) -> Unit,
    onLoadMore: () -> Unit,
    onRetryCompare: () -> Unit,
    onResolveAllConflicts: (String) -> Unit,
    onTapItem: (SyncActionItem) -> Unit,
) {
    val colors = LocalSfsColors.current

    if (wizard.previewLoading) {
        val stageTitle = when (previewStatus?.stage) {
            "scanning" -> "正在扫描两侧文件夹"
            "rules" -> "正在加载忽略规则"
            "hashing" -> "正在逐个比对文件内容"
            "diffing" -> "正在整理差异清单"
            else -> if (wizard.options.compare == SyncCompareMode.CONTENT) {
                "正在比对文件内容"
            } else {
                "正在对比两侧文件夹"
            }
        }
        val leftLabel = if (wizard.isLocal) "左侧已扫描" else "手机已扫描"
        val rightLabel = if (wizard.isLocal) "右侧已扫描" else "对方已扫描"

        Box(
            modifier = Modifier
                .fillMaxSize()
                .padding(horizontal = 24.dp),
            contentAlignment = Alignment.Center,
        ) {
            SfsCard(contentPadding = PaddingValues(22.dp)) {
                Column(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(16.dp),
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        CircularProgressIndicator(modifier = Modifier.size(24.dp), strokeWidth = 2.6.dp)
                        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text(
                                text = stageTitle,
                                style = MaterialTheme.typography.titleMedium,
                            )
                            val elapsed = previewStatus?.elapsedMs ?: 0L
                            if (elapsed > 0L) {
                                Text(
                                    text = "已用 ${FormatUtils.formatElapsed(elapsed)}",
                                    style = MaterialTheme.typography.labelSmall.tabular(),
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }
                    }

                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Surface(
                            shape = RoundedCornerShape(12.dp),
                            color = MaterialTheme.colorScheme.surfaceContainerLow,
                            modifier = Modifier.weight(1f),
                        ) {
                            Column(
                                modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                                verticalArrangement = Arrangement.spacedBy(2.dp),
                            ) {
                                Text(
                                    text = leftLabel,
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                                Text(
                                    text = "${previewStatus?.localScanned ?: 0L} 项",
                                    style = MaterialTheme.typography.titleMedium.tabular(),
                                    color = MaterialTheme.colorScheme.onSurface,
                                )
                            }
                        }
                        Surface(
                            shape = RoundedCornerShape(12.dp),
                            color = MaterialTheme.colorScheme.surfaceContainerLow,
                            modifier = Modifier.weight(1f),
                        ) {
                            Column(
                                modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                                verticalArrangement = Arrangement.spacedBy(2.dp),
                            ) {
                                Text(
                                    text = rightLabel,
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                                Text(
                                    text = "${previewStatus?.remoteScanned ?: 0L} 项",
                                    style = MaterialTheme.typography.titleMedium.tabular(),
                                    color = MaterialTheme.colorScheme.onSurface,
                                )
                            }
                        }
                    }

                    val curPath = previewStatus?.currentPath.orEmpty()
                    if (curPath.isNotBlank()) {
                        Surface(
                            shape = RoundedCornerShape(10.dp),
                            color = MaterialTheme.colorScheme.surfaceContainerLow,
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Row(
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Icon(
                                    Icons.Rounded.Folder,
                                    contentDescription = null,
                                    tint = MaterialTheme.colorScheme.primary,
                                    modifier = Modifier.size(15.dp),
                                )
                                Text(
                                    text = curPath,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }
            }
        }
        return
    }

    val preview = wizard.preview
    if (preview == null) {
        Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text(
                    text = "未能获取对比结果",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                FilledTonalButton(onClick = onRetryCompare, shape = RoundedCornerShape(12.dp)) {
                    Text("重新对比")
                }
            }
        }
        return
    }

    if (preview.totalItems == 0 && wizard.previewFilter == "diff" && wizard.previewSearch.isEmpty()) {
        Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(10.dp),
                modifier = Modifier.padding(32.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(56.dp)
                        .clip(RoundedCornerShape(18.dp))
                        .background(colors.successBg),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        Icons.Rounded.CheckCircle,
                        contentDescription = null,
                        tint = colors.successFg,
                        modifier = Modifier.size(30.dp),
                    )
                }
                Text(
                    text = "两个文件夹已完全一致",
                    style = MaterialTheme.typography.titleMedium,
                )
                if (preview.equalCount > 0) {
                    Text(
                        text = "共核对 ${preview.equalCount} 项，两侧内容相同",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    FilledTonalButton(
                        onClick = { onSetFilter("all") },
                        shape = RoundedCornerShape(12.dp),
                    ) {
                        Text("查看全部 ${preview.equalCount} 项文件")
                    }
                }
                if (preview.skippedCount > 0) {
                    Text(
                        text = "已自动跳过 ${preview.skippedCount} 个无权限或不可读项目",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
        return
    }

    val listState = rememberLazyListState()
    LaunchedEffect(wizard.previewFilter, wizard.previewSearch) {
        listState.scrollToItem(0)
    }
    val shouldLoadMore by remember(wizard.previewItems.size, wizard.previewHasMore) {
        derivedStateOf {
            if (!wizard.previewHasMore) return@derivedStateOf false
            val lastVisible = listState.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: 0
            lastVisible >= (wizard.previewItems.size - 40).coerceAtLeast(0)
        }
    }
    LaunchedEffect(
        shouldLoadMore,
        wizard.previewItems.size,
        wizard.previewLoadingMore,
        wizard.previewMutating,
    ) {
        if (shouldLoadMore && !wizard.previewLoadingMore && !wizard.previewMutating) {
            onLoadMore()
        }
    }

    val copyCount = (preview.actionableCount - preview.deleteCount).coerceAtLeast(0)
    val allCount = preview.totalItems + preview.equalCount

    Column(modifier = Modifier.fillMaxSize()) {
        // Pinned compact filter & stats header
        Surface(color = MaterialTheme.colorScheme.surface) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 14.dp, vertical = 7.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                if (searchExpanded || wizard.previewSearch.isNotEmpty()) {
                    OutlinedTextField(
                        value = wizard.previewSearch,
                        onValueChange = onSetSearch,
                        singleLine = true,
                        shape = RoundedCornerShape(12.dp),
                        placeholder = {
                            Text(
                                when (wizard.previewFilter) {
                                    "all" -> "在全部 $allCount 项文件中搜索"
                                    "same" -> "在 ${preview.equalCount} 项相同文件中搜索"
                                    else -> "在 ${preview.totalItems} 项差异中搜索文件名"
                                },
                            )
                        },
                        leadingIcon = { Icon(Icons.Rounded.Search, contentDescription = null) },
                        trailingIcon = {
                            if (wizard.previewSearch.isNotEmpty()) {
                                IconButton(onClick = { onSetSearch("") }) {
                                    Icon(Icons.Rounded.Close, contentDescription = "清除")
                                }
                            }
                        },
                        modifier = Modifier.fillMaxWidth(),
                    )
                }

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        text = when {
                            wizard.previewFilter == "all" && wizard.previewSearch.isEmpty() ->
                                "全部 $allCount 项（${preview.totalItems} 项差异，${preview.equalCount} 项相同）"
                            wizard.previewFilter == "same" && wizard.previewSearch.isEmpty() ->
                                "相同文件 ${preview.equalCount} 项（无需同步）"
                            wizard.previewFilter == "all" ->
                                "匹配 ${wizard.previewTotalMatched} 项（共 $allCount 项文件）"
                            wizard.previewFilter == "same" ->
                                "匹配 ${wizard.previewTotalMatched} 项（共 ${preview.equalCount} 项相同）"
                            wizard.previewSearch.isNotEmpty() || wizard.previewFilter != "diff" ->
                                "匹配 ${wizard.previewTotalMatched} 项（共 ${preview.totalItems} 项差异）"
                            preview.equalCount > 0 ->
                                "共 ${preview.totalItems} 项差异（另有 ${preview.equalCount} 项相同）"
                            else ->
                                "共 ${preview.totalItems} 项差异"
                        },
                        style = MaterialTheme.typography.labelLarge.tabular(),
                        modifier = Modifier.weight(1f),
                    )
                    if (preview.totalBytes > 0L) {
                        Spacer(Modifier.width(8.dp))
                        Text(
                            text = FormatUtils.formatBytes(preview.totalBytes),
                            style = MaterialTheme.typography.labelMedium.tabular(),
                            color = MaterialTheme.colorScheme.primary,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                }

                LazyRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    item {
                        PreviewFilterPill(
                            label = "仅差异 ${preview.totalItems}",
                            selected = wizard.previewFilter == "diff",
                            onClick = { onSetFilter("diff") },
                        )
                    }
                    item {
                        PreviewFilterPill(
                            label = "全部 $allCount",
                            selected = wizard.previewFilter == "all",
                            onClick = { onSetFilter("all") },
                        )
                    }
                    if (copyCount > 0 || wizard.previewFilter == "copy") {
                        item {
                            PreviewFilterPill(
                                label = "复制 $copyCount",
                                selected = wizard.previewFilter == "copy",
                                onClick = { onSetFilter("copy") },
                            )
                        }
                    }
                    if (preview.deleteCount > 0 || wizard.previewFilter == "delete") {
                        item {
                            PreviewFilterPill(
                                label = "删除 ${preview.deleteCount}",
                                selected = wizard.previewFilter == "delete",
                                onClick = { onSetFilter("delete") },
                            )
                        }
                    }
                    if (preview.conflictCount > 0 || wizard.previewFilter == "conflict") {
                        item {
                            PreviewFilterPill(
                                label = "冲突 ${preview.conflictCount}",
                                selected = wizard.previewFilter == "conflict",
                                onClick = { onSetFilter("conflict") },
                            )
                        }
                    }
                    if (preview.manualSkippedCount > 0 || wizard.previewFilter == "skip") {
                        item {
                            PreviewFilterPill(
                                label = "跳过 ${preview.manualSkippedCount}",
                                selected = wizard.previewFilter == "skip",
                                onClick = { onSetFilter("skip") },
                            )
                        }
                    }
                    if (preview.equalCount > 0 || wizard.previewFilter == "same") {
                        item {
                            PreviewFilterPill(
                                label = "相同 ${preview.equalCount}",
                                selected = wizard.previewFilter == "same",
                                onClick = { onSetFilter("same") },
                            )
                        }
                    }
                }
            }
        }
        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)

        // Hoist vector painters & text styles outside LazyColumn for zero-jank 120Hz scrolling!
        val uploadPainter = rememberVectorPainter(Icons.Rounded.ArrowUpward)
        val downloadPainter = rememberVectorPainter(Icons.Rounded.ArrowDownward)
        val deletePainter = rememberVectorPainter(Icons.Rounded.DeleteOutline)
        val mkdirPainter = rememberVectorPainter(Icons.Rounded.CreateNewFolder)
        val conflictPainter = rememberVectorPainter(Icons.Rounded.WarningAmber)
        val skipPainter = rememberVectorPainter(Icons.Rounded.Block)
        val samePainter = rememberVectorPainter(Icons.Rounded.CheckCircle)
        val folderPainter = rememberVectorPainter(Icons.Rounded.Folder)
        val arrowForwardPainter = rememberVectorPainter(Icons.AutoMirrored.Rounded.ArrowForward)
        val bodyMediumStyle = MaterialTheme.typography.bodyMedium
        val subTextStyle = MaterialTheme.typography.labelSmall.tabular()
        val surfaceColor = MaterialTheme.colorScheme.surface
        val primaryColor = MaterialTheme.colorScheme.primary
        val primaryContainer = MaterialTheme.colorScheme.primaryContainer
        val onSurface = MaterialTheme.colorScheme.onSurface
        val onSurfaceVariant = MaterialTheme.colorScheme.onSurfaceVariant
        val surfaceContainerHigh = MaterialTheme.colorScheme.surfaceContainerHigh
        val surfaceContainerLow = MaterialTheme.colorScheme.surfaceContainerLow
        val dividerColor = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.7f)

        // Full-height native LazyColumn — zero truncation walls, seamless virtual scroll!
        LazyColumn(
            state = listState,
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f),
            contentPadding = PaddingValues(bottom = 12.dp),
        ) {
            if (preview.conflictCount > 0) {
                item(key = "banner_conflict") {
                    Surface(
                        color = colors.warningBg.copy(alpha = 0.65f),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(horizontal = 16.dp, vertical = 10.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Icon(
                                    Icons.Rounded.WarningAmber,
                                    contentDescription = null,
                                    tint = colors.warningFg,
                                    modifier = Modifier.size(18.dp),
                                )
                                Text(
                                    text = "${preview.conflictCount} 个文件两侧均有修改，可一键处理或点击单条选择",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = colors.warningFg,
                                )
                            }
                            FlowRow(
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                if (!peerReadOnly) {
                                    FilledTonalButton(
                                        onClick = { onResolveAllConflicts("upload") },
                                        shape = RoundedCornerShape(10.dp),
                                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                    ) {
                                        Text(
                                            if (wizard.isLocal) "全用左侧" else "全用手机",
                                            style = MaterialTheme.typography.labelMedium,
                                        )
                                    }
                                }
                                FilledTonalButton(
                                    onClick = { onResolveAllConflicts("download") },
                                    shape = RoundedCornerShape(10.dp),
                                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                ) {
                                    Text(
                                        if (wizard.isLocal) "全用右侧" else "全用对方",
                                        style = MaterialTheme.typography.labelMedium,
                                    )
                                }
                                OutlinedButton(
                                    onClick = { onResolveAllConflicts("skip") },
                                    shape = RoundedCornerShape(10.dp),
                                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                ) {
                                    Text("全部跳过", style = MaterialTheme.typography.labelMedium)
                                }
                            }
                        }
                    }
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                }
            }

            if (preview.deleteCount > 0) {
                item(key = "banner_delete") {
                    val delMode = wizard.options.deletion
                    val isPermanent = delMode == SyncDeletionMode.PERMANENT
                    Surface(
                        color = if (isPermanent) colors.dangerBg.copy(alpha = 0.65f)
                        else colors.infoBg.copy(alpha = 0.65f),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Row(
                            modifier = Modifier.padding(horizontal = 16.dp, vertical = 9.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Icon(
                                if (isPermanent) Icons.Rounded.WarningAmber else Icons.Rounded.Info,
                                contentDescription = null,
                                tint = if (isPermanent) colors.dangerFg else colors.infoFg,
                                modifier = Modifier.size(16.dp),
                            )
                            Text(
                                text = when (delMode) {
                                    SyncDeletionMode.PERMANENT ->
                                        "将永久删除 ${preview.deleteCount} 项，点击任意文件可单独跳过"
                                    SyncDeletionMode.RECYCLE ->
                                        if (preview.localDeleteCount > 0) {
                                            "远程清理项移入对方回收站；手机端 ${preview.localDeleteCount} 项无法移入回收站，将直接删除"
                                        } else {
                                            "将把远程 ${preview.deleteCount} 项移入对方系统回收站"
                                        }
                                    SyncDeletionMode.VERSIONS ->
                                        "清理 ${preview.deleteCount} 项前会自动备份到历史版本文件夹"
                                },
                                style = MaterialTheme.typography.bodySmall,
                                color = if (isPermanent) colors.dangerFg else colors.infoFg,
                            )
                        }
                    }
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                }
            }

            if (wizard.previewItems.isEmpty()) {
                item(key = "empty_filter") {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 48.dp, horizontal = 24.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "当前筛选条件下没有匹配的文件",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            } else {
                items(
                    items = wizard.previewItems,
                    key = { "${it.action}:${it.relPath}" },
                    contentType = { 1 },
                ) { item ->
                    val painter = when (item.action) {
                        "upload" -> uploadPainter
                        "download" -> downloadPainter
                        "delete-remote", "delete-local" -> deletePainter
                        "mkdir-remote", "mkdir-local" -> mkdirPainter
                        "conflict" -> conflictPainter
                        "skip" -> skipPainter
                        "same" -> samePainter
                        else -> folderPainter
                    }
                    ModernPreviewFileRow(
                        item = item,
                        iconPainter = painter,
                        arrowForwardPainter = arrowForwardPainter,
                        isLocal = wizard.isLocal,
                        surfaceColor = surfaceColor,
                        primaryColor = primaryColor,
                        primaryContainer = primaryContainer,
                        onSurface = onSurface,
                        onSurfaceVariant = onSurfaceVariant,
                        surfaceContainerHigh = surfaceContainerHigh,
                        surfaceContainerLow = surfaceContainerLow,
                        dividerColor = dividerColor,
                        bodyStyle = bodyMediumStyle,
                        subStyle = subTextStyle,
                        onTapItem = onTapItem,
                    )
                }
            }
        }
    }
}

@Composable
private fun PreviewFilterPill(
    label: String,
    selected: Boolean,
    onClick: () -> Unit,
) {
    Surface(
        shape = RoundedCornerShape(999.dp),
        color = if (selected) {
            MaterialTheme.colorScheme.primary
        } else {
            MaterialTheme.colorScheme.surfaceContainerLow
        },
        modifier = Modifier
            .clip(RoundedCornerShape(999.dp))
            .clickable(onClick = onClick),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelMedium.tabular(),
            fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
            color = if (selected) {
                MaterialTheme.colorScheme.onPrimary
            } else {
                MaterialTheme.colorScheme.onSurfaceVariant
            },
            maxLines = 1,
            softWrap = false,
            modifier = Modifier.padding(horizontal = 11.dp, vertical = 5.dp),
        )
    }
}

@Composable
private fun ModernPreviewFileRow(
    item: SyncActionItem,
    iconPainter: Painter,
    arrowForwardPainter: Painter,
    isLocal: Boolean,
    surfaceColor: Color,
    primaryColor: Color,
    primaryContainer: Color,
    onSurface: Color,
    onSurfaceVariant: Color,
    surfaceContainerHigh: Color,
    surfaceContainerLow: Color,
    dividerColor: Color,
    bodyStyle: TextStyle,
    subStyle: TextStyle,
    onTapItem: (SyncActionItem) -> Unit,
) {
    val colors = LocalSfsColors.current
    val (tint, bg, tag) = when (item.action) {
        "upload" -> Triple(
            primaryColor,
            primaryContainer,
            if (isLocal) "左→右" else "上传",
        )
        "download" -> Triple(
            colors.successFg,
            colors.successBg,
            if (isLocal) "右→左" else "下载",
        )
        "delete-remote" -> Triple(
            colors.dangerFg,
            colors.dangerBg,
            if (isLocal) "删右侧" else "删对方",
        )
        "delete-local" -> Triple(
            colors.dangerFg,
            colors.dangerBg,
            if (isLocal) "删左侧" else "删手机",
        )
        "mkdir-remote" -> Triple(
            colors.infoFg,
            colors.infoBg,
            if (isLocal) "建右侧" else "建对方",
        )
        "mkdir-local" -> Triple(
            colors.infoFg,
            colors.infoBg,
            if (isLocal) "建左侧" else "建手机",
        )
        "conflict" -> Triple(
            colors.warningFg,
            colors.warningBg,
            "冲突",
        )
        "skip" -> Triple(
            colors.mutedText,
            surfaceContainerHigh,
            "跳过",
        )
        "same" -> Triple(
            colors.mutedText,
            surfaceContainerLow,
            "相同",
        )
        else -> Triple(
            onSurfaceVariant,
            surfaceContainerHigh,
            item.action,
        )
    }

    val leafName = remember(item.relPath) { item.relPath.substringAfterLast('/') }
    val parentPath = remember(item.relPath) { item.relPath.substringBeforeLast('/', "") }
    val editable = item.action != "same"
    val sizeText = remember(item.isDir, item.size) {
        if (!item.isDir && item.size > 0L) FormatUtils.formatBytes(item.size) else ""
    }

    Column(modifier = Modifier.fillMaxWidth().background(surfaceColor)) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .clickable(enabled = editable) { onTapItem(item) }
                .padding(horizontal = 14.dp, vertical = 7.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(30.dp)
                    .background(bg, RoundedCornerShape(8.dp)),
                contentAlignment = Alignment.Center,
            ) {
                Icon(painter = iconPainter, contentDescription = null, tint = tint, modifier = Modifier.size(16.dp))
            }

            Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Text(
                    text = leafName,
                    style = bodyStyle,
                    fontWeight = FontWeight.Medium,
                    color = if (item.action == "skip" || item.action == "same") colors.mutedText
                    else onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                val subText = when {
                    item.action == "conflict" && !item.conflictReason.isNullOrBlank() -> item.conflictReason
                    parentPath.isNotEmpty() && sizeText.isNotEmpty() -> "$parentPath   $sizeText"
                    parentPath.isNotEmpty() -> parentPath
                    sizeText.isNotEmpty() -> sizeText
                    item.isDir -> "文件夹"
                    else -> null
                }
                if (subText != null) {
                    Text(
                        text = subText,
                        style = subStyle,
                        color = if (item.action == "conflict") colors.warningFg else onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            if (isLocal && item.action == "upload") {
                DirectionStatusPill(
                    fromText = "左",
                    toText = "右",
                    arrowPainter = arrowForwardPainter,
                    containerColor = bg,
                    contentColor = tint,
                )
            } else if (isLocal && item.action == "download") {
                DirectionStatusPill(
                    fromText = "右",
                    toText = "左",
                    arrowPainter = arrowForwardPainter,
                    containerColor = bg,
                    contentColor = tint,
                )
            } else {
                StatusPill(
                    text = tag,
                    containerColor = bg,
                    contentColor = tint,
                )
            }
        }
        HorizontalDivider(
            modifier = Modifier.padding(start = 54.dp),
            thickness = 0.5.dp,
            color = dividerColor,
        )
    }
}

// --- Step 4 Body: Clean Live Progress & Completion Report ---

@Composable
private fun WizardRunningBody(
    job: ActiveJob?,
    onRetryCompare: () -> Unit,
) {
    val colors = LocalSfsColors.current
    var showAllWarnings by remember(job?.jobId) { mutableStateOf(false) }

    if (job == null) {
        Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            CircularProgressIndicator()
        }
        return
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 20.dp, vertical = 24.dp),
        verticalArrangement = Arrangement.spacedBy(20.dp),
    ) {
        if (job.running) {
            val metadataOnly = job.bytesTotal == 0L && job.itemsTotal > 0L
            val rawProgress = when {
                job.bytesTotal > 0L -> (job.bytesDone.toFloat() / job.bytesTotal.toFloat()).coerceIn(0f, 1f)
                job.itemsTotal > 0L -> (job.itemsDone.toFloat() / job.itemsTotal.toFloat()).coerceIn(0f, 1f)
                else -> null
            }
            val pct = rawProgress?.let { "${(it * 100).toInt()}%" }
            val eta = FormatUtils.formatEta(job.bytesTotal - job.bytesDone, job.speedBps)

            SfsCard(contentPadding = PaddingValues(22.dp)) {
                Column(verticalArrangement = Arrangement.spacedBy(16.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.Bottom,
                    ) {
                        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            val fpsText = FormatUtils.formatFilesPerSec(job.filesPerSec)
                            Row(
                                verticalAlignment = Alignment.Bottom,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Text(
                                    text = when {
                                        job.speedBps > 0L -> FormatUtils.formatSpeed(job.speedBps)
                                        metadataOnly -> "正在处理变更…"
                                        else -> "正在准备同步…"
                                    },
                                    style = MaterialTheme.typography.headlineSmall.tabular(),
                                    color = MaterialTheme.colorScheme.primary,
                                )
                                if (fpsText.isNotEmpty()) {
                                    Text(
                                        text = fpsText,
                                        style = MaterialTheme.typography.labelMedium.tabular(),
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        modifier = Modifier.padding(bottom = 3.dp),
                                    )
                                }
                            }
                            Text(
                                text = if (metadataOnly) {
                                    "已完成 ${job.itemsDone} / ${job.itemsTotal} 项"
                                } else {
                                    buildString {
                                        append("${FormatUtils.formatBytes(job.bytesDone)} / ${FormatUtils.formatBytes(job.bytesTotal)}")
                                        if (eta != null) append("（剩余 $eta）")
                                    }
                                },
                                style = MaterialTheme.typography.bodySmall.tabular(),
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        if (pct != null) {
                            StatusPill(
                                text = pct,
                                containerColor = MaterialTheme.colorScheme.primaryContainer,
                                contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
                            )
                        }
                    }

                    if (rawProgress != null) {
                        val anim by animateFloatAsState(targetValue = rawProgress, label = "run_prog")
                        LinearProgressIndicator(
                            progress = { anim },
                            modifier = Modifier
                                .fillMaxWidth()
                                .height(8.dp)
                                .clip(RoundedCornerShape(999.dp)),
                            strokeCap = StrokeCap.Round,
                        )
                    } else {
                        LinearProgressIndicator(
                            modifier = Modifier
                                .fillMaxWidth()
                                .height(8.dp)
                                .clip(RoundedCornerShape(999.dp)),
                            strokeCap = StrokeCap.Round,
                        )
                    }

                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        if (job.currentFile.isNotBlank()) {
                            Surface(
                                shape = RoundedCornerShape(10.dp),
                                color = MaterialTheme.colorScheme.surfaceContainerLow,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Row(
                                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                                ) {
                                    Text(
                                        text = "正在同步",
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.primary,
                                        fontWeight = FontWeight.SemiBold,
                                        maxLines = 1,
                                        softWrap = false,
                                    )
                                    Text(
                                        text = job.currentFile,
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurface,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                        modifier = Modifier.weight(1f),
                                    )
                                }
                            }
                        }
                        Text(
                            text = "进度 ${job.itemsDone} / ${job.itemsTotal} 项",
                            style = MaterialTheme.typography.labelSmall.tabular(),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
        } else if (job.completed && job.summary != null) {
            val s = job.summary
            val hasSkips = s.skippedCount > 0L
            Column(
                modifier = Modifier.fillMaxWidth(),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(60.dp)
                        .clip(RoundedCornerShape(20.dp))
                        .background(if (hasSkips) colors.warningBg else colors.successBg),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = if (hasSkips) Icons.Rounded.WarningAmber else Icons.Rounded.CheckCircle,
                        contentDescription = null,
                        tint = if (hasSkips) colors.warningFg else colors.successFg,
                        modifier = Modifier.size(32.dp),
                    )
                }
                Text(
                    text = if (hasSkips) "同步已完成（跳过 ${s.skippedCount} 项）" else "同步已完成",
                    style = MaterialTheme.typography.titleLarge,
                )
                val perfLine = buildList {
                    if (job.elapsedMs > 0L) add("耗时 ${FormatUtils.formatElapsed(job.elapsedMs)}")
                    if (job.avgSpeedBps > 0L) add("平均 ${FormatUtils.formatSpeed(job.avgSpeedBps)}")
                    val fps = FormatUtils.formatFilesPerSec(job.filesPerSec)
                    if (fps.isNotEmpty()) add(fps)
                }.joinToString("   ")
                if (perfLine.isNotEmpty()) {
                    Text(
                        text = perfLine,
                        style = MaterialTheme.typography.bodySmall.tabular(),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                MetricTile(
                    label = "已同步文件",
                    value = "${s.filesTransferred}",
                    modifier = Modifier.weight(1f),
                )
                MetricTile(
                    label = "传输大小",
                    value = FormatUtils.formatBytes(s.bytesTransferred),
                    modifier = Modifier.weight(1f),
                )
            }
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                MetricTile(
                    label = "新建文件夹",
                    value = "${s.dirsCreated}",
                    modifier = Modifier.weight(1f),
                )
                MetricTile(
                    label = "清理或归档",
                    value = "${s.itemsDeleted}",
                    modifier = Modifier.weight(1f),
                )
            }

            if (s.warnings.isNotEmpty()) {
                val shown = if (showAllWarnings) s.warnings else s.warnings.take(4)
                SfsCard(
                    containerColor = colors.warningBg.copy(alpha = 0.55f),
                    borderColor = colors.warningFg.copy(alpha = 0.25f),
                    contentPadding = PaddingValues(14.dp),
                ) {
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(
                            text = "跳过明细 (${s.skippedCount})",
                            style = MaterialTheme.typography.titleSmall,
                            color = colors.warningFg,
                        )
                        shown.forEachIndexed { idx, w ->
                            Text(
                                text = "${idx + 1}. $w",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 2,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        if (s.warnings.size > 4) {
                            TextButton(
                                onClick = { showAllWarnings = !showAllWarnings },
                                contentPadding = PaddingValues(0.dp),
                            ) {
                                Text(if (showAllWarnings) "收起" else "查看全部 ${s.warnings.size} 条")
                            }
                        }
                    }
                }
            }

            FilledTonalButton(
                onClick = onRetryCompare,
                shape = RoundedCornerShape(14.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text("再次对比检查")
            }
        } else if (job.failed) {
            Column(
                modifier = Modifier.fillMaxWidth(),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(52.dp)
                        .clip(RoundedCornerShape(16.dp))
                        .background(colors.dangerBg),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        Icons.Rounded.ErrorOutline,
                        contentDescription = null,
                        tint = colors.dangerFg,
                        modifier = Modifier.size(28.dp),
                    )
                }
                Text("同步未能完成", style = MaterialTheme.typography.titleLarge)
            }

            SfsCard(
                borderColor = colors.dangerFg.copy(alpha = 0.24f),
                contentPadding = PaddingValues(14.dp),
            ) {
                Text(
                    text = job.error.ifBlank { "同步意外中止，请检查连接或文件权限后重试" },
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            FilledTonalButton(
                onClick = onRetryCompare,
                shape = RoundedCornerShape(14.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text("重新对比")
            }
        }
    }
}

@Composable
private fun MetricTile(
    label: String,
    value: String,
    modifier: Modifier = Modifier,
) {
    SfsCard(modifier = modifier, contentPadding = PaddingValues(14.dp)) {
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(
                text = label,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Text(
                text = value,
                style = MaterialTheme.typography.titleMedium.tabular(),
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

// --- Full-Screen Advanced Sync Settings Overlay ---

private enum class AdvancedPickerSheet {
    COMPARE,
    TOLERANCE,
    DELETION,
    VERSION_STYLE,
    VERSION_RETAIN,
}

private data class PickerSheetOption<T>(
    val value: T,
    val title: String,
    val desc: String,
)

private val ToleranceChoices = listOf(
    PickerSheetOption(0, "自动", "根据设备文件系统自动匹配常见时间误差"),
    PickerSheetOption(2, "2 秒", "适合 FAT32、U 盘或跨系统传输产生的 1–2 秒差异"),
    PickerSheetOption(5, "5 秒", "放宽至 5 秒以内的修改时间误差"),
    PickerSheetOption(60, "60 秒", "忽略 1 分钟以内的修改时间偏差"),
)

private val RetainChoices = listOf(
    PickerSheetOption(0, "不限", "保留所有历史备份，不自动清理旧版本"),
    PickerSheetOption(5, "5 份", "每个文件最多保留最近 5 个历史版本"),
    PickerSheetOption(10, "10 份", "每个文件最多保留最近 10 个历史版本"),
    PickerSheetOption(20, "20 份", "每个文件最多保留最近 20 个历史版本"),
)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun SyncAdvancedSettingsOverlay(
    options: SyncOptionsConfig,
    remoteHasRecycleBin: Boolean,
    onUpdateOptions: ((SyncOptionsConfig) -> SyncOptionsConfig) -> Unit,
    onDismiss: () -> Unit,
) {
    BackHandler(onBack = onDismiss)
    val barAndCutout = WindowInsets.systemBars.union(WindowInsets.displayCutout)
    var activeSheet by remember { mutableStateOf<AdvancedPickerSheet?>(null) }
    var showFiltersOverlay by remember { mutableStateOf(false) }

    val deletionChoices = remember(remoteHasRecycleBin) {
        if (remoteHasRecycleBin) {
            listOf(
                SyncDeletionMode.RECYCLE,
                SyncDeletionMode.PERMANENT,
                SyncDeletionMode.VERSIONS,
            )
        } else {
            listOf(
                SyncDeletionMode.PERMANENT,
                SyncDeletionMode.VERSIONS,
            )
        }
    }
    val effectiveDeletion = if (!remoteHasRecycleBin && options.deletion == SyncDeletionMode.RECYCLE) {
        SyncDeletionMode.PERMANENT
    } else {
        options.deletion
    }
    val toleranceLabel = remember(options.toleranceSec) {
        ToleranceChoices.find { it.value == options.toleranceSec }?.title ?: "${options.toleranceSec} 秒"
    }
    val retainLabel = remember(options.versionRetain) {
        RetainChoices.find { it.value == options.versionRetain }?.title ?: "${options.versionRetain} 份"
    }
    // Order preset groups cleanly like PC: App Cache & System Temp first, then project/dev caches.
    val orderedFilterGroups = remember {
        val byIndex = SyncFilterGroups.associateBy { it.index }
        listOf(1, 0, 2, 3, 4, 5, 6).mapNotNull { byIndex[it] }
    }

    Surface(
        modifier = Modifier
            .fillMaxSize()
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClick = {},
            ),
        color = MaterialTheme.colorScheme.background,
    ) {
        Scaffold(
            modifier = Modifier.fillMaxSize(),
            contentWindowInsets = WindowInsets(0),
            containerColor = MaterialTheme.colorScheme.background,
            topBar = {
                Surface(color = MaterialTheme.colorScheme.surface) {
                    Column(
                        modifier = Modifier.windowInsetsPadding(
                            barAndCutout.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal),
                        ),
                    ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 4.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            IconButton(onClick = onDismiss) {
                                Icon(Icons.AutoMirrored.Rounded.ArrowBack, contentDescription = "返回")
                            }
                            Text(
                                text = "高级设置",
                                style = MaterialTheme.typography.titleMedium,
                                modifier = Modifier.weight(1f),
                            )
                            TextButton(onClick = onDismiss) {
                                Text("完成", fontWeight = FontWeight.SemiBold)
                            }
                        }
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    }
                }
            },
        ) { innerPadding ->
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(innerPadding)
                    .windowInsetsPadding(
                        barAndCutout
                            .only(WindowInsetsSides.Bottom + WindowInsetsSides.Horizontal)
                            .union(WindowInsets.ime),
                    )
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 16.dp, vertical = 14.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                SectionHeader(title = "比对与保护")
                SfsCard(contentPadding = PaddingValues(vertical = 4.dp)) {
                    Column {
                        AdvancedPickerRow(
                            title = "文件比较方式",
                            value = options.compare.label,
                            subtitle = options.compare.desc,
                            onClick = { activeSheet = AdvancedPickerSheet.COMPARE },
                        )
                        if (options.compare == SyncCompareMode.TIME_SIZE) {
                            HorizontalDivider(
                                modifier = Modifier.padding(horizontal = 16.dp),
                                color = MaterialTheme.colorScheme.outlineVariant,
                            )
                            AdvancedPickerRow(
                                title = "时间容差",
                                value = toleranceLabel,
                                subtitle = "允许两侧文件修改时间存在少量误差",
                                onClick = { activeSheet = AdvancedPickerSheet.TOLERANCE },
                            )
                        }
                        HorizontalDivider(
                            modifier = Modifier.padding(horizontal = 16.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        AdvancedPickerRow(
                            title = "删除与覆盖保护",
                            value = effectiveDeletion.label,
                            subtitle = effectiveDeletion.desc,
                            onClick = { activeSheet = AdvancedPickerSheet.DELETION },
                        )
                        if (effectiveDeletion == SyncDeletionMode.VERSIONS) {
                            HorizontalDivider(
                                modifier = Modifier.padding(horizontal = 16.dp),
                                color = MaterialTheme.colorScheme.outlineVariant,
                            )
                            AdvancedPickerRow(
                                title = "历史版本归档方式",
                                value = options.versionStyle.label,
                                subtitle = options.versionStyle.desc,
                                onClick = { activeSheet = AdvancedPickerSheet.VERSION_STYLE },
                            )
                            if (options.versionStyle != SyncVersionStyle.REPLACE) {
                                HorizontalDivider(
                                    modifier = Modifier.padding(horizontal = 16.dp),
                                    color = MaterialTheme.colorScheme.outlineVariant,
                                )
                                AdvancedPickerRow(
                                    title = "每文件保留份数",
                                    value = retainLabel,
                                    subtitle = "超出份数时自动清理最早的备份",
                                    onClick = { activeSheet = AdvancedPickerSheet.VERSION_RETAIN },
                                )
                            }
                        }
                    }
                }

                SectionHeader(title = "文件筛选")
                SfsCard(contentPadding = PaddingValues(vertical = 4.dp)) {
                    val activeFilterCount = options.filters.activeRuleCount()
                    val filterSummary = buildList {
                        val cacheOn = options.filters.groups.getOrElse(1) { false } || options.filters.cacheTag
                        if (cacheOn) add("跳过缓存")
                        val ignoreCount = options.filters.ignores.count { it }
                        if (ignoreCount > 0) add("读取 $ignoreCount 种忽略文件")
                        val otherGroups = options.filters.groups.withIndex().count { it.index != 1 && it.value }
                        if (otherGroups > 0) add("$otherGroups 类预设排除")
                        if (options.filters.include.isNotBlank() || options.filters.exclude.isNotBlank()) add("自定义规则")
                        if (options.filters.minKb > 0L || options.filters.maxKb > 0L || options.filters.days > 0) add("大小/日期限制")
                    }.joinToString("、").ifEmpty { "支持 .gitignore 等忽略文件、CACHEDIR.TAG 及大小日期筛选" }

                    AdvancedPickerRow(
                        title = "过滤与忽略规则",
                        value = if (activeFilterCount > 0) "已启用 $activeFilterCount 项" else "未设置",
                        subtitle = filterSummary,
                        onClick = { showFiltersOverlay = true },
                    )
                }

                SectionHeader(title = "校验与容错")
                SfsCard(contentPadding = PaddingValues(16.dp)) {
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        AdvancedSwitchRow(
                            title = "复制后校验文件内容",
                            subtitle = "写入完成后重新核对文件内容，防止存储异常损坏",
                            checked = options.verify,
                            onCheckedChange = { v -> onUpdateOptions { it.copy(verify = v) } },
                        )
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        AdvancedSwitchRow(
                            title = "跳过无权限或被占用的文件",
                            subtitle = "遇到单个文件无法读写时记录提示并继续同步其余文件",
                            checked = options.continueOnError,
                            onCheckedChange = { v -> onUpdateOptions { it.copy(continueOnError = v) } },
                        )
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        AdvancedSwitchRow(
                            title = "记录双向同步历史",
                            subtitle = "双向同步时自动识别删除以及双方同时修改冲突",
                            checked = options.useHistory,
                            onCheckedChange = { v -> onUpdateOptions { it.copy(useHistory = v) } },
                        )
                    }
                }

                Spacer(Modifier.height(12.dp))
            }
        }
    }

    // BottomSheet pickers for every discrete choice (zero truncated segmented tabs!)
    when (activeSheet) {
        AdvancedPickerSheet.COMPARE -> OptionPickerBottomSheet(
            title = "选择文件比较方式",
            options = SyncCompareMode.entries.map { PickerSheetOption(it, it.label, it.desc) },
            selectedValue = options.compare,
            onSelect = { cmp ->
                onUpdateOptions { it.copy(compare = cmp) }
                activeSheet = null
            },
            onDismiss = { activeSheet = null },
        )

        AdvancedPickerSheet.TOLERANCE -> OptionPickerBottomSheet(
            title = "选择时间容差",
            options = ToleranceChoices,
            selectedValue = options.toleranceSec,
            onSelect = { sec ->
                onUpdateOptions { it.copy(toleranceSec = sec) }
                activeSheet = null
            },
            onDismiss = { activeSheet = null },
        )

        AdvancedPickerSheet.DELETION -> OptionPickerBottomSheet(
            title = "删除与覆盖保护",
            options = deletionChoices.map { PickerSheetOption(it, it.label, it.desc) },
            selectedValue = effectiveDeletion,
            onSelect = { del ->
                onUpdateOptions { it.copy(deletion = del) }
                activeSheet = null
            },
            onDismiss = { activeSheet = null },
        )

        AdvancedPickerSheet.VERSION_STYLE -> OptionPickerBottomSheet(
            title = "历史版本归档方式",
            options = SyncVersionStyle.entries.map { PickerSheetOption(it, it.label, it.desc) },
            selectedValue = options.versionStyle,
            onSelect = { st ->
                onUpdateOptions { it.copy(versionStyle = st) }
                activeSheet = null
            },
            onDismiss = { activeSheet = null },
        )

        AdvancedPickerSheet.VERSION_RETAIN -> OptionPickerBottomSheet(
            title = "每文件保留份数",
            options = RetainChoices,
            selectedValue = options.versionRetain,
            onSelect = { n ->
                onUpdateOptions { it.copy(versionRetain = n) }
                activeSheet = null
            },
            onDismiss = { activeSheet = null },
        )

        null -> {}
    }

    // Dedicated full-screen PC-parity File Filters sub-overlay (.gitignore, CACHEDIR.TAG, presets, custom, size/date)
    if (showFiltersOverlay) {
        SyncFiltersOverlay(
            filters = options.filters,
            onUpdateFilters = { updater ->
                onUpdateOptions { cur -> cur.copy(filters = updater(cur.filters)) }
            },
            onDismiss = { showFiltersOverlay = false },
        )
    }
}

@Composable
private fun SyncFiltersOverlay(
    filters: SyncFiltersConfig,
    onUpdateFilters: ((SyncFiltersConfig) -> SyncFiltersConfig) -> Unit,
    onDismiss: () -> Unit,
) {
    BackHandler(onBack = onDismiss)
    val barAndCutout = WindowInsets.systemBars.union(WindowInsets.displayCutout)
    val appCacheMeta = remember { SyncFilterGroups.first { it.index == 1 } }
    val otherGroups = remember { SyncFilterGroups.filter { it.index != 1 } }
    // Order ignore files intuitively: .gitignore, .ignore, .rgignore first, then ecosystem ones.
    val orderedIgnores = remember {
        val byIdx = SyncIgnoreFiles.associateBy { it.index }
        listOf(0, 1, 5, 2, 3, 4, 6).mapNotNull { byIdx[it] }
    }

    Surface(
        modifier = Modifier
            .fillMaxSize()
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClick = {},
            ),
        color = MaterialTheme.colorScheme.background,
    ) {
        Scaffold(
            modifier = Modifier.fillMaxSize(),
            contentWindowInsets = WindowInsets(0),
            containerColor = MaterialTheme.colorScheme.background,
            topBar = {
                Surface(color = MaterialTheme.colorScheme.surface) {
                    Column(
                        modifier = Modifier.windowInsetsPadding(
                            barAndCutout.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal),
                        ),
                    ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 4.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            IconButton(onClick = onDismiss) {
                                Icon(Icons.AutoMirrored.Rounded.ArrowBack, contentDescription = "返回")
                            }
                            Text(
                                text = "文件筛选",
                                style = MaterialTheme.typography.titleMedium,
                                modifier = Modifier.weight(1f),
                            )
                            if (filters.activeRuleCount() > 0) {
                                TextButton(onClick = { onUpdateFilters { SyncFiltersConfig() } }) {
                                    Text("重置", color = MaterialTheme.colorScheme.onSurfaceVariant)
                                }
                            }
                            TextButton(onClick = onDismiss) {
                                Text("完成", fontWeight = FontWeight.SemiBold)
                            }
                        }
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    }
                }
            },
        ) { innerPadding ->
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(innerPadding)
                    .windowInsetsPadding(
                        barAndCutout
                            .only(WindowInsetsSides.Bottom + WindowInsetsSides.Horizontal)
                            .union(WindowInsets.ime),
                    )
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 16.dp, vertical = 14.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                // 1. 缓存目录 (matches PC: App Cache + CACHEDIR.TAG)
                SectionHeader(title = "缓存目录")
                SfsCard(contentPadding = PaddingValues(vertical = 4.dp)) {
                    Column {
                        val appCacheChecked = filters.groups.getOrElse(appCacheMeta.index) { false }
                        FilterCheckRow(
                            title = appCacheMeta.label,
                            subtitle = appCacheMeta.hint,
                            checked = appCacheChecked,
                            onCheckedChange = { checked ->
                                onUpdateFilters { cur ->
                                    val updated = cur.groups.toMutableList()
                                    while (updated.size <= appCacheMeta.index) updated.add(false)
                                    updated[appCacheMeta.index] = checked
                                    cur.copy(groups = updated)
                                }
                            },
                        )
                        HorizontalDivider(
                            modifier = Modifier.padding(start = 52.dp, end = 16.dp),
                            color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.7f),
                        )
                        FilterCheckRow(
                            title = "CACHEDIR.TAG 标记",
                            subtitle = "自动跳过含标准缓存标记的目录，两侧均受保护",
                            checked = filters.cacheTag,
                            onCheckedChange = { checked ->
                                onUpdateFilters { it.copy(cacheTag = checked) }
                            },
                        )
                    }
                }

                // 2. 其他排除项 (matches PC)
                SectionHeader(title = "其他排除项")
                SfsCard(contentPadding = PaddingValues(vertical = 4.dp)) {
                    Column {
                        otherGroups.forEachIndexed { idx, g ->
                            val active = filters.groups.getOrElse(g.index) { false }
                            if (idx > 0) {
                                HorizontalDivider(
                                    modifier = Modifier.padding(start = 52.dp, end = 16.dp),
                                    color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.7f),
                                )
                            }
                            FilterCheckRow(
                                title = g.label,
                                subtitle = g.hint,
                                checked = active,
                                onCheckedChange = { checked ->
                                    onUpdateFilters { cur ->
                                        val updated = cur.groups.toMutableList()
                                        while (updated.size <= g.index) updated.add(false)
                                        updated[g.index] = checked
                                        cur.copy(groups = updated)
                                    }
                                },
                            )
                        }
                    }
                }

                // 3. 读取忽略文件 (.gitignore, .ignore, .rgignore, .dockerignore, .npmignore, .prettierignore, .eslintignore)
                SectionHeader(title = "读取忽略文件")
                SfsCard(contentPadding = PaddingValues(vertical = 6.dp)) {
                    Column {
                        Text(
                            text = "勾选后读取对应忽略文件，两侧均跳过匹配的文件与目录",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.padding(horizontal = 16.dp, vertical = 6.dp),
                        )
                        orderedIgnores.forEachIndexed { idx, ig ->
                            val active = filters.ignores.getOrElse(ig.index) { false }
                            if (idx > 0) {
                                HorizontalDivider(
                                    modifier = Modifier.padding(start = 52.dp, end = 16.dp),
                                    color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.7f),
                                )
                            }
                            FilterCheckRow(
                                title = ig.name,
                                subtitle = ig.hint,
                                checked = active,
                                onCheckedChange = { checked ->
                                    onUpdateFilters { cur ->
                                        val updated = cur.ignores.toMutableList()
                                        while (updated.size <= ig.index) updated.add(false)
                                        updated[ig.index] = checked
                                        cur.copy(ignores = updated)
                                    }
                                },
                            )
                        }
                    }
                }

                // 4. 自定义匹配
                SectionHeader(title = "自定义匹配")
                SfsCard(contentPadding = PaddingValues(16.dp)) {
                    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        Text(
                            text = "每行一条，支持 *、**、? 通配符；仅包含留空表示同步全部文件，排除优先级更高。",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        OutlinedTextField(
                            value = filters.include,
                            onValueChange = { v -> onUpdateFilters { it.copy(include = v) } },
                            label = { Text("仅包含（留空表示全部）") },
                            placeholder = { Text("例如：*.jpg") },
                            minLines = 2,
                            maxLines = 4,
                            shape = RoundedCornerShape(12.dp),
                            modifier = Modifier.fillMaxWidth(),
                        )
                        OutlinedTextField(
                            value = filters.exclude,
                            onValueChange = { v -> onUpdateFilters { it.copy(exclude = v) } },
                            label = { Text("排除") },
                            placeholder = { Text("例如：*.tmp 或 backup/") },
                            minLines = 2,
                            maxLines = 4,
                            shape = RoundedCornerShape(12.dp),
                            modifier = Modifier.fillMaxWidth(),
                        )
                    }
                }

                // 5. 大小与日期
                SectionHeader(title = "大小与日期")
                SfsCard(contentPadding = PaddingValues(16.dp)) {
                    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        Text(
                            text = "留空或填 0 表示不限制",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        NumericSettingRow(
                            label = "最小大小（KB）",
                            value = if (filters.minKb > 0L) filters.minKb.toString() else "",
                            onValueChange = { v ->
                                val num = v.filter { it.isDigit() }.toLongOrNull() ?: 0L
                                onUpdateFilters { it.copy(minKb = num) }
                            },
                        )
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.7f))
                        NumericSettingRow(
                            label = "最大大小（KB）",
                            value = if (filters.maxKb > 0L) filters.maxKb.toString() else "",
                            onValueChange = { v ->
                                val num = v.filter { it.isDigit() }.toLongOrNull() ?: 0L
                                onUpdateFilters { it.copy(maxKb = num) }
                            },
                        )
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.7f))
                        NumericSettingRow(
                            label = "最近修改（天）",
                            value = if (filters.days > 0) filters.days.toString() else "",
                            onValueChange = { v ->
                                val num = v.filter { it.isDigit() }.toIntOrNull() ?: 0
                                onUpdateFilters { it.copy(days = num) }
                            },
                        )
                    }
                }

                Spacer(Modifier.height(12.dp))
            }
        }
    }
}

@Composable
private fun FilterCheckRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .toggleable(
                value = checked,
                role = Role.Checkbox,
                onValueChange = onCheckedChange,
            )
            .padding(horizontal = 12.dp, vertical = 9.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Checkbox(checked = checked, onCheckedChange = null)
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = title,
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun AdvancedPickerRow(
    title: String,
    value: String,
    subtitle: String,
    onClick: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            Text(
                text = title,
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = value,
                style = MaterialTheme.typography.labelLarge,
                color = MaterialTheme.colorScheme.primary,
                fontWeight = FontWeight.Medium,
                maxLines = 1,
                softWrap = false,
            )
            Icon(
                Icons.AutoMirrored.Rounded.KeyboardArrowRight,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.size(18.dp),
            )
        }
    }
}

@Composable
private fun NumericSettingRow(
    label: String,
    value: String,
    onValueChange: (String) -> Unit,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.weight(1f),
        )
        OutlinedTextField(
            value = value,
            onValueChange = onValueChange,
            placeholder = { Text("不限") },
            singleLine = true,
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
            shape = RoundedCornerShape(10.dp),
            modifier = Modifier.width(120.dp),
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun <T> OptionPickerBottomSheet(
    title: String,
    options: List<PickerSheetOption<T>>,
    selectedValue: T,
    onSelect: (T) -> Unit,
    onDismiss: () -> Unit,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        shape = RoundedCornerShape(topStart = 24.dp, topEnd = 24.dp),
        containerColor = MaterialTheme.colorScheme.surface,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp)
                .padding(bottom = 28.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(
                text = title,
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold,
                modifier = Modifier.padding(bottom = 4.dp),
            )
            options.forEach { opt ->
                val selected = opt.value == selectedValue
                Surface(
                    shape = RoundedCornerShape(16.dp),
                    color = if (selected) {
                        MaterialTheme.colorScheme.primaryContainer.copy(alpha = 0.42f)
                    } else {
                        MaterialTheme.colorScheme.surfaceContainerLow
                    },
                    border = if (selected) {
                        BorderStroke(1.2.dp, MaterialTheme.colorScheme.primary.copy(alpha = 0.55f))
                    } else {
                        null
                    },
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(16.dp))
                        .clickable { onSelect(opt.value) },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 16.dp, vertical = 14.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Column(
                            modifier = Modifier.weight(1f),
                            verticalArrangement = Arrangement.spacedBy(3.dp),
                        ) {
                            Text(
                                text = opt.title,
                                style = MaterialTheme.typography.bodyLarge,
                                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                                color = if (selected) MaterialTheme.colorScheme.primary
                                else MaterialTheme.colorScheme.onSurface,
                            )
                            Text(
                                text = opt.desc,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        if (selected) {
                            Icon(
                                Icons.Rounded.Check,
                                contentDescription = "已选中",
                                tint = MaterialTheme.colorScheme.primary,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun AdvancedSwitchRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .clip(RoundedCornerShape(12.dp))
            .toggleable(
                value = checked,
                role = Role.Switch,
                onValueChange = onCheckedChange,
            )
            .padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Column(modifier = Modifier.weight(1f).padding(end = 12.dp)) {
            Text(title, style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.Medium)
            Text(
                subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Switch(checked = checked, onCheckedChange = null)
    }
}
