package io.shadowfilesync.android.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material.icons.rounded.Edit
import androidx.compose.material.icons.rounded.Link
import androidx.compose.material.icons.rounded.LinkOff
import androidx.compose.material.icons.rounded.Lock
import androidx.compose.material.icons.rounded.MoreVert
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Sync
import androidx.compose.material.icons.rounded.VerifiedUser
import androidx.compose.material.icons.rounded.Wifi
import androidx.compose.material.icons.rounded.WifiOff
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.shadowfilesync.android.nativebridge.ActiveSession
import io.shadowfilesync.android.nativebridge.DiscoveredPeer
import io.shadowfilesync.android.nativebridge.OutgoingConnect
import io.shadowfilesync.android.nativebridge.ServingStatus
import io.shadowfilesync.android.nativebridge.Snapshot
import io.shadowfilesync.android.ui.components.DeviceAvatar
import io.shadowfilesync.android.ui.components.FormatUtils
import io.shadowfilesync.android.ui.components.SasCodeVisual
import io.shadowfilesync.android.ui.components.SectionHeader
import io.shadowfilesync.android.ui.components.SfsCard
import io.shadowfilesync.android.ui.components.StatusPill
import io.shadowfilesync.android.ui.components.StoragePermissionBanner
import io.shadowfilesync.android.ui.theme.LocalSfsColors
import io.shadowfilesync.android.ui.theme.tabular
import io.shadowfilesync.android.viewmodel.AppUiState

@Composable
fun ConnectScreen(
    uiState: AppUiState,
    onRequestStoragePermission: () -> Unit,
    onEditDeviceName: (String) -> Unit,
    onRefreshNetwork: () -> Unit,
    onConnectDiscovered: (String) -> Unit,
    onConnectManual: (String) -> Unit,
    onCancelOutgoing: () -> Unit,
    onDisconnectServing: () -> Unit,
    onToggleReadOnly: (Boolean) -> Unit,
    onDisconnectSession: (String) -> Unit,
    onRemoveSession: (String) -> Unit,
    onRepairSession: (ActiveSession) -> Unit,
    onQuickSyncWith: (String) -> Unit,
    onCopiedNotice: (String) -> Unit,
) {
    val snap = uiState.snapshot
    var showRenameDialog by remember { mutableStateOf(false) }
    var confirmDisconnectServing by remember { mutableStateOf(false) }
    var confirmDisconnectSession by remember { mutableStateOf<ActiveSession?>(null) }
    var confirmRemoveSession by remember { mutableStateOf<ActiveSession?>(null) }
    var confirmRepairSession by remember { mutableStateOf<ActiveSession?>(null) }
    var manualAddr by rememberSaveable { mutableStateOf("") }
    val context = LocalContext.current
    val keyboard = LocalSoftwareKeyboardController.current
    val focusManager = LocalFocusManager.current
    val colors = LocalSfsColors.current

    val submitManual = {
        if (manualAddr.isNotBlank() && snap.outgoingConnect == null) {
            keyboard?.hide()
            focusManager.clearFocus()
            onConnectManual(manualAddr)
        }
    }

    LazyColumn(
        modifier = Modifier.fillMaxSize(),
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        if (!uiState.hasAllFilesAccess) {
            item(key = "storage_perm") {
                StoragePermissionBanner(onRequestPermission = onRequestStoragePermission)
            }
        }

        // Local Device Brand Hero Card
        item(key = "hero") {
            LocalDeviceHeroCard(
                snap = snap,
                onEditName = { showRenameDialog = true },
                onRefresh = onRefreshNetwork,
                onCopyAddress = { text ->
                    val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                    cm.setPrimaryClip(ClipData.newPlainText("ShadowFileSync", text))
                    onCopiedNotice("已复制本机地址：$text")
                },
            )
        }

        // Active Controlled-Peer Banner
        snap.serving?.let { serving ->
            item(key = "serving") {
                ServingLiveBanner(
                    serving = serving,
                    readOnly = snap.readOnly,
                    onToggleReadOnly = { onToggleReadOnly(!snap.readOnly) },
                    onRequestDisconnect = {
                        if (serving.sendBps > 0 || serving.recvBps > 0 || serving.activeLanes > 0) {
                            confirmDisconnectServing = true
                        } else {
                            onDisconnectServing()
                        }
                    },
                )
            }
        }

        // Outgoing Pairing Progress Card
        snap.outgoingConnect?.let { outgoing ->
            item(key = "outgoing") {
                OutgoingPairCard(outgoing = outgoing, onCancel = onCancelOutgoing)
            }
        }

        // Connected Peers Section
        if (snap.activeSessions.isNotEmpty()) {
            item(key = "hdr_connected") {
                SectionHeader(title = "已连接设备 (${snap.activeSessions.size})")
            }
            items(snap.activeSessions, key = { "sess_${it.deviceId}" }) { session ->
                ConnectedSessionCard(
                    session = session,
                    onSync = { onQuickSyncWith(session.deviceId) },
                    onDisconnect = {
                        if (snap.activeJob?.running == true) {
                            confirmDisconnectSession = session
                        } else {
                            onDisconnectSession(session.deviceId)
                        }
                    },
                    onRepair = { confirmRepairSession = session },
                    onRemove = { confirmRemoveSession = session },
                )
            }
        }

        // Nearby Auto-Discovered Peers
        item(key = "hdr_nearby") {
            SectionHeader(
                title = "附近设备 (${snap.discoveredPeers.size})",
                trailing = {
                    if (snap.isDiscovering) {
                        StatusPill(
                            text = "搜索中",
                            icon = Icons.Rounded.Wifi,
                            containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
                            contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                },
            )
        }

        if (snap.discoveredPeers.isEmpty()) {
            item(key = "empty_nearby") {
                SfsCard(contentPadding = PaddingValues(vertical = 26.dp, horizontal = 20.dp)) {
                    Column(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Icon(
                            Icons.Rounded.Wifi,
                            contentDescription = null,
                            tint = MaterialTheme.colorScheme.primary.copy(alpha = 0.72f),
                            modifier = Modifier.size(34.dp),
                        )
                        Text(
                            text = "正在查找同一 Wi-Fi 下的设备",
                            style = MaterialTheme.typography.titleSmall,
                            textAlign = TextAlign.Center,
                        )
                        Text(
                            text = "在电脑或另一台手机打开 ShadowFileSync 即可自动发现，也可在下方输入 IP 连接",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            textAlign = TextAlign.Center,
                        )
                    }
                }
            }
        } else {
            items(snap.discoveredPeers, key = { "disc_${it.deviceId}" }) { peer ->
                DiscoveredPeerCard(
                    peer = peer,
                    busy = snap.outgoingConnect != null,
                    onConnect = { onConnectDiscovered(peer.deviceId) },
                )
            }
        }

        // Manual IP Direct Connect Card
        item(key = "manual_connect") {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                SectionHeader(title = "手动 IP 直连")
                SfsCard(contentPadding = PaddingValues(14.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        OutlinedTextField(
                            value = manualAddr,
                            onValueChange = { manualAddr = it },
                            placeholder = {
                                Text(
                                    "192.168.1.100 或 IP:端口",
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            },
                            singleLine = true,
                            shape = RoundedCornerShape(14.dp),
                            keyboardOptions = KeyboardOptions(
                                keyboardType = KeyboardType.Uri,
                                imeAction = ImeAction.Go,
                            ),
                            keyboardActions = KeyboardActions(onGo = { submitManual() }),
                            modifier = Modifier.weight(1f),
                        )
                        Button(
                            onClick = submitManual,
                            enabled = manualAddr.isNotBlank() && snap.outgoingConnect == null,
                            shape = RoundedCornerShape(14.dp),
                            contentPadding = PaddingValues(horizontal = 14.dp, vertical = 12.dp),
                            modifier = Modifier.heightIn(min = 56.dp),
                        ) {
                            Icon(Icons.Rounded.Link, contentDescription = null, modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("直连", maxLines = 1, softWrap = false, overflow = TextOverflow.Ellipsis)
                        }
                    }
                }
            }
        }

        item(key = "bottom_pad") { Spacer(Modifier.height(16.dp)) }
    }

    if (showRenameDialog) {
        var nameInput by remember(snap.deviceName) { mutableStateOf(snap.deviceName) }
        val focusRequester = remember { FocusRequester() }
        LaunchedEffect(Unit) { focusRequester.requestFocus() }

        val saveName = {
            if (nameInput.trim().isNotEmpty()) {
                onEditDeviceName(nameInput)
                showRenameDialog = false
            }
        }

        AlertDialog(
            onDismissRequest = { showRenameDialog = false },
            title = { Text("修改本机显示名称") },
            text = {
                OutlinedTextField(
                    value = nameInput,
                    onValueChange = { nameInput = it },
                    singleLine = true,
                    shape = RoundedCornerShape(12.dp),
                    placeholder = { Text("如：我的手机 / Pixel 9") },
                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done),
                    keyboardActions = KeyboardActions(onDone = { saveName() }),
                    modifier = Modifier
                        .fillMaxWidth()
                        .focusRequester(focusRequester),
                )
            },
            confirmButton = {
                Button(onClick = saveName, enabled = nameInput.trim().isNotEmpty()) { Text("保存") }
            },
            dismissButton = {
                TextButton(onClick = { showRenameDialog = false }) { Text("取消") }
            },
        )
    }

    if (confirmDisconnectServing) {
        AlertDialog(
            onDismissRequest = { confirmDisconnectServing = false },
            title = { Text("断开正在进行的联机传输？") },
            text = { Text("对方设备当前正在高速读写本机文件，强制断开会中断传输任务。") },
            confirmButton = {
                Button(
                    onClick = {
                        confirmDisconnectServing = false
                        onDisconnectServing()
                    },
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                ) { Text("确认断开") }
            },
            dismissButton = {
                TextButton(onClick = { confirmDisconnectServing = false }) { Text("继续传输") }
            },
        )
    }

    confirmDisconnectSession?.let { targetSession ->
        AlertDialog(
            onDismissRequest = { confirmDisconnectSession = null },
            title = { Text("确认断开「${targetSession.deviceName}」？") },
            text = { Text("当前有正在进行的同步任务，断开连接会立即中止任务。") },
            confirmButton = {
                Button(
                    onClick = {
                        confirmDisconnectSession = null
                        onDisconnectSession(targetSession.deviceId)
                    },
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                ) { Text("确认断开") }
            },
            dismissButton = {
                TextButton(onClick = { confirmDisconnectSession = null }) { Text("继续同步") }
            },
        )
    }

    confirmRepairSession?.let { target ->
        AlertDialog(
            onDismissRequest = { confirmRepairSession = null },
            title = { Text("移除信任并重新配对？") },
            text = {
                Text("将断开与「${target.deviceName}」的连接、清除本机保存的信任凭据，并立即发起新的验证码配对。")
            },
            confirmButton = {
                Button(
                    onClick = {
                        val sess = target
                        confirmRepairSession = null
                        onRepairSession(sess)
                    },
                ) { Text("重新配对") }
            },
            dismissButton = {
                TextButton(onClick = { confirmRepairSession = null }) { Text("取消") }
            },
        )
    }

    confirmRemoveSession?.let { target ->
        AlertDialog(
            onDismissRequest = { confirmRemoveSession = null },
            title = { Text("移除已连接设备「${target.deviceName}」？") },
            text = {
                Text("将断开当前联机并清除本机保存的信任记录，下次连接时需要重新核对配对验证码。")
            },
            confirmButton = {
                Button(
                    onClick = {
                        val id = target.deviceId
                        confirmRemoveSession = null
                        onRemoveSession(id)
                    },
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                ) { Text("确认移除") }
            },
            dismissButton = {
                TextButton(onClick = { confirmRemoveSession = null }) { Text("取消") }
            },
        )
    }
}

@Composable
private fun LocalDeviceHeroCard(
    snap: Snapshot,
    onEditName: () -> Unit,
    onRefresh: () -> Unit,
    onCopyAddress: (String) -> Unit,
) {
    val colors = LocalSfsColors.current
    val gradient = Brush.linearGradient(
        colors = listOf(colors.heroStart, colors.heroEnd),
    )
    val addrText = when {
        snap.lanIp.isNotBlank() && snap.listenPort > 0 -> "${snap.lanIp}:${snap.listenPort}"
        snap.lanIp.isNotBlank() -> snap.lanIp
        else -> "等待局域网连接…"
    }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(24.dp))
            .background(gradient)
            .padding(horizontal = 20.dp, vertical = 18.dp),
    ) {
        Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Text(
                            text = snap.deviceName,
                            style = MaterialTheme.typography.headlineSmall,
                            color = Color.White,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier
                                .weight(1f, fill = false)
                                .clickable(onClick = onEditName),
                        )
                        IconButton(onClick = onEditName) {
                            Icon(
                                Icons.Rounded.Edit,
                                contentDescription = "重命名",
                                tint = Color.White.copy(alpha = 0.9f),
                                modifier = Modifier.size(18.dp),
                            )
                        }
                    }
                    Text(
                        text = "本机编号 ${snap.shortId.ifBlank { "—" }}",
                        style = MaterialTheme.typography.bodySmall,
                        color = Color.White.copy(alpha = 0.85f),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                Spacer(Modifier.width(8.dp))
                Surface(
                    shape = RoundedCornerShape(14.dp),
                    color = Color.Black.copy(alpha = 0.22f),
                    modifier = Modifier
                        .size(48.dp)
                        .clip(RoundedCornerShape(14.dp))
                        .clickable(onClick = onRefresh),
                ) {
                    Box(contentAlignment = Alignment.Center) {
                        Icon(
                            Icons.Rounded.Refresh,
                            contentDescription = "刷新网络",
                            tint = Color.White,
                            modifier = Modifier.size(20.dp),
                        )
                    }
                }
            }

            Surface(
                shape = RoundedCornerShape(12.dp),
                color = Color.Black.copy(alpha = 0.22f),
                modifier = Modifier
                    .heightIn(min = 48.dp)
                    .clip(RoundedCornerShape(12.dp))
                    .clickable(enabled = snap.lanIp.isNotBlank()) { onCopyAddress(addrText) },
            ) {
                Row(
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Icon(
                        imageVector = if (snap.lanIp.isNotBlank()) Icons.Rounded.Wifi else Icons.Rounded.WifiOff,
                        contentDescription = null,
                        tint = if (snap.lanIp.isNotBlank()) Color(0xFF93E6C3) else Color(0xFFFDE68A),
                        modifier = Modifier.size(16.dp),
                    )
                    Text(
                        text = addrText,
                        fontFamily = FontFamily.Monospace,
                        style = MaterialTheme.typography.labelLarge,
                        color = Color.White,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                    if (snap.lanIp.isNotBlank()) {
                        Icon(
                            Icons.Rounded.ContentCopy,
                            contentDescription = "复制",
                            tint = Color.White.copy(alpha = 0.9f),
                            modifier = Modifier.size(15.dp),
                        )
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ServingLiveBanner(
    serving: ServingStatus,
    readOnly: Boolean,
    onToggleReadOnly: () -> Unit,
    onRequestDisconnect: () -> Unit,
) {
    val colors = LocalSfsColors.current
    SfsCard(
        containerColor = colors.successBg.copy(alpha = 0.42f),
        borderColor = colors.successFg.copy(alpha = 0.28f),
        contentPadding = PaddingValues(16.dp),
    ) {
        Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                DeviceAvatar(
                    os = serving.controllerOs,
                    form = serving.controllerForm,
                    tint = colors.successFg,
                    containerColor = colors.successBg,
                    size = 44.dp,
                )
                Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = "正被「${serving.controllerName}」访问",
                            style = MaterialTheme.typography.titleSmall,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        StatusPill(
                            text = "联机中",
                            containerColor = colors.successBg,
                            contentColor = colors.successFg,
                        )
                    }
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = serving.controllerOs,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            softWrap = false,
                        )
                        Text(
                            text = serving.controllerAddr,
                            style = MaterialTheme.typography.bodySmall.tabular(),
                            fontFamily = FontFamily.Monospace,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
            }

            if (serving.currentActivity.isNotBlank()) {
                Surface(
                    shape = RoundedCornerShape(10.dp),
                    color = MaterialTheme.colorScheme.surface.copy(alpha = 0.72f),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        text = serving.currentActivity,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurface,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                    )
                }
            }

            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                StatusPill(
                    text = "↑ ${FormatUtils.formatSpeed(serving.sendBps)}",
                    containerColor = MaterialTheme.colorScheme.surface.copy(alpha = 0.85f),
                    contentColor = MaterialTheme.colorScheme.onSurface,
                )
                StatusPill(
                    text = "↓ ${FormatUtils.formatSpeed(serving.recvBps)}",
                    containerColor = MaterialTheme.colorScheme.surface.copy(alpha = 0.85f),
                    contentColor = MaterialTheme.colorScheme.onSurface,
                )
                StatusPill(
                    text = "已处理 ${serving.itemsProcessed} 项",
                    containerColor = MaterialTheme.colorScheme.surface.copy(alpha = 0.85f),
                    contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                OutlinedButton(
                    onClick = onToggleReadOnly,
                    shape = RoundedCornerShape(12.dp),
                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 10.dp),
                    modifier = Modifier.weight(1f),
                ) {
                    Icon(Icons.Rounded.Lock, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(6.dp))
                    Text(
                        if (readOnly) "允许写入" else "只读保护",
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                Button(
                    onClick = onRequestDisconnect,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                    shape = RoundedCornerShape(12.dp),
                    contentPadding = PaddingValues(horizontal = 14.dp, vertical = 10.dp),
                ) {
                    Icon(Icons.Rounded.LinkOff, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(4.dp))
                    Text("断开", maxLines = 1, softWrap = false, overflow = TextOverflow.Ellipsis)
                }
            }
        }
    }
}

@Composable
private fun OutgoingPairCard(
    outgoing: OutgoingConnect,
    onCancel: () -> Unit,
) {
    SfsCard(contentPadding = PaddingValues(18.dp)) {
        Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                CircularProgressIndicator(modifier = Modifier.size(22.dp), strokeWidth = 2.5.dp)
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = when {
                            outgoing.sasDigits != null && outgoing.rePair -> "已自动发起重新配对…"
                            outgoing.sasDigits != null -> "等待对方确认配对…"
                            else -> "正在连接 ${outgoing.targetLabel}…"
                        },
                        style = MaterialTheme.typography.titleSmall,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (outgoing.sasDigits != null && outgoing.rePair) {
                        Text(
                            text = "对方需要重新确认本次联机，请在对方设备上核对验证码并允许连接",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    } else {
                        outgoing.peerName?.let { name ->
                            Text(
                                text = "$name (${outgoing.peerOs.orEmpty()})",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }
                TextButton(onClick = onCancel) { Text("取消") }
            }

            if (outgoing.sasDigits != null && outgoing.sasColors != null) {
                SasCodeVisual(digits = outgoing.sasDigits, colors = outgoing.sasColors)
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ConnectedSessionCard(
    session: ActiveSession,
    onSync: () -> Unit,
    onDisconnect: () -> Unit,
    onRepair: () -> Unit,
    onRemove: () -> Unit,
) {
    val colors = LocalSfsColors.current
    var menuExpanded by remember { mutableStateOf(false) }
    SfsCard(contentPadding = PaddingValues(16.dp)) {
        Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                DeviceAvatar(
                    os = session.os,
                    form = session.form,
                    tint = MaterialTheme.colorScheme.primary,
                    containerColor = MaterialTheme.colorScheme.primaryContainer,
                )
                Column(modifier = Modifier.weight(1f)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = session.deviceName,
                            style = MaterialTheme.typography.titleMedium,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        StatusPill(
                            text = if (session.reconnecting) "重连中" else FormatUtils.formatRtt(session.rttMs),
                            containerColor = if (session.reconnecting) colors.warningBg else colors.successBg,
                            contentColor = if (session.reconnecting) colors.warningFg else colors.successFg,
                        )
                    }
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = session.os,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            softWrap = false,
                        )
                        Text(
                            text = session.remoteAddr,
                            style = MaterialTheme.typography.bodySmall.tabular(),
                            fontFamily = FontFamily.Monospace,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                Box {
                    IconButton(onClick = { menuExpanded = true }) {
                        Icon(
                            Icons.Rounded.MoreVert,
                            contentDescription = "管理设备",
                            tint = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    DropdownMenu(
                        expanded = menuExpanded,
                        onDismissRequest = { menuExpanded = false },
                    ) {
                        DropdownMenuItem(
                            text = { Text("断开连接") },
                            leadingIcon = {
                                Icon(Icons.Rounded.LinkOff, contentDescription = null)
                            },
                            onClick = {
                                menuExpanded = false
                                onDisconnect()
                            },
                        )
                        DropdownMenuItem(
                            text = { Text("移除信任并重新配对") },
                            leadingIcon = {
                                Icon(Icons.Rounded.Refresh, contentDescription = null)
                            },
                            onClick = {
                                menuExpanded = false
                                onRepair()
                            },
                        )
                        DropdownMenuItem(
                            text = { Text("移除此设备", color = MaterialTheme.colorScheme.error) },
                            leadingIcon = {
                                Icon(
                                    Icons.Rounded.DeleteOutline,
                                    contentDescription = null,
                                    tint = MaterialTheme.colorScheme.error,
                                )
                            },
                            onClick = {
                                menuExpanded = false
                                onRemove()
                            },
                        )
                    }
                }
            }

            if (session.readOnly || session.restricted || session.bytesSent > 0 || session.bytesRecv > 0) {
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    if (session.readOnly) {
                        StatusPill(
                            text = "对方只读",
                            containerColor = colors.warningBg,
                            contentColor = colors.warningFg,
                        )
                    }
                    if (session.restricted) {
                        StatusPill(
                            text = "限定共享目录",
                            containerColor = MaterialTheme.colorScheme.secondaryContainer,
                            contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                        )
                    }
                    if (session.bytesSent > 0 || session.bytesRecv > 0) {
                        StatusPill(
                            text = "累计 ↑${FormatUtils.formatBytes(session.bytesSent)} ↓${FormatUtils.formatBytes(session.bytesRecv)}",
                            containerColor = MaterialTheme.colorScheme.surfaceContainer,
                            contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }

            Button(
                onClick = onSync,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth(),
                contentPadding = PaddingValues(horizontal = 14.dp, vertical = 11.dp),
            ) {
                Icon(Icons.Rounded.Sync, contentDescription = null, modifier = Modifier.size(17.dp))
                Spacer(Modifier.width(6.dp))
                Text("同步文件夹", maxLines = 1, softWrap = false)
            }
        }
    }
}

@Composable
private fun DiscoveredPeerCard(
    peer: DiscoveredPeer,
    busy: Boolean,
    onConnect: () -> Unit,
) {
    val colors = LocalSfsColors.current
    SfsCard(
        modifier = Modifier
            .clip(RoundedCornerShape(20.dp))
            .clickable(enabled = !busy, onClick = onConnect),
        contentPadding = PaddingValues(14.dp),
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            DeviceAvatar(
                os = peer.os,
                form = peer.form,
                tint = MaterialTheme.colorScheme.secondary,
                containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
            )
            Column(modifier = Modifier.weight(1f)) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Text(
                        text = peer.deviceName,
                        style = MaterialTheme.typography.titleSmall,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                    if (peer.trusted) {
                        Icon(
                            Icons.Rounded.VerifiedUser,
                            contentDescription = "已信任",
                            tint = colors.successFg,
                            modifier = Modifier.size(16.dp),
                        )
                    }
                }
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(
                        text = peer.os,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        softWrap = false,
                    )
                    Text(
                        text = peer.addr,
                        style = MaterialTheme.typography.bodySmall.tabular(),
                        fontFamily = FontFamily.Monospace,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            FilledTonalButton(
                onClick = onConnect,
                enabled = !busy,
                shape = RoundedCornerShape(12.dp),
                contentPadding = PaddingValues(horizontal = 14.dp, vertical = 10.dp),
            ) {
                Text(
                    if (peer.trusted) "重连" else "连接",
                    maxLines = 1,
                    softWrap = false,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}
