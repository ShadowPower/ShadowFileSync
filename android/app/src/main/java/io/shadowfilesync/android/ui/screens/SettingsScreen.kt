package io.shadowfilesync.android.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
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
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.Link
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.shadowfilesync.android.nativebridge.TrustedPeer
import io.shadowfilesync.android.ui.components.DeviceAvatar
import io.shadowfilesync.android.ui.components.FormatUtils
import io.shadowfilesync.android.ui.components.SectionHeader
import io.shadowfilesync.android.ui.components.SfsCard
import io.shadowfilesync.android.ui.components.StatusPill
import io.shadowfilesync.android.ui.components.StoragePermissionBanner
import io.shadowfilesync.android.ui.theme.LocalSfsColors
import io.shadowfilesync.android.ui.theme.tabular
import io.shadowfilesync.android.viewmodel.AppUiState
import kotlin.math.roundToInt

private val BufferPresets = listOf(16, 32, 48, 64, 96, 128)

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun SettingsScreen(
    uiState: AppUiState,
    onRequestStoragePermission: () -> Unit,
    onSetAutoAcceptTrusted: (Boolean) -> Unit,
    onSetReadOnly: (Boolean) -> Unit,
    onSetAccessScope: (restricted: Boolean, roots: List<String>) -> Unit,
    onAddRestrictedRoot: () -> Unit,
    onRemoveRestrictedRoot: (String) -> Unit,
    onSetBufferMib: (Int) -> Unit,
    onConnectTrusted: (String) -> Unit,
    onForgetTrusted: (String) -> Unit,
    onCopiedNotice: (String) -> Unit,
) {
    val snap = uiState.snapshot
    val colors = LocalSfsColors.current
    val context = LocalContext.current
    var sliderVal by remember(snap.bufferMib) {
        mutableFloatStateOf(snap.bufferMib.coerceIn(16, 192).toFloat())
    }
    var pendingForgetPeer by remember { mutableStateOf<TrustedPeer?>(null) }

    LazyColumn(
        modifier = Modifier.fillMaxSize(),
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        if (!uiState.hasAllFilesAccess) {
            item(key = "perm") {
                StoragePermissionBanner(onRequestPermission = onRequestStoragePermission)
            }
        }

        // Local Access & Security Settings
        item(key = "security_hdr") { SectionHeader(title = "访问与安全") }
        item(key = "security_card") {
            SfsCard(contentPadding = PaddingValues(16.dp)) {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    SettingSwitchRow(
                        title = "已信任设备自动通过",
                        subtitle = "已配对的电脑或手机再次连接时无需重新核对验证码",
                        checked = snap.autoAcceptTrusted,
                        onCheckedChange = onSetAutoAcceptTrusted,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "只读模式",
                        subtitle = "开启后对方只能查看和下载，不能修改或删除本机文件",
                        checked = snap.readOnly,
                        onCheckedChange = onSetReadOnly,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)

                    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        Text(
                            "共享文件夹范围",
                            style = MaterialTheme.typography.bodyMedium,
                            fontWeight = FontWeight.Medium,
                        )
                        val fontScale = LocalDensity.current.fontScale
                        val screenWidthDp = LocalConfiguration.current.screenWidthDp
                        val compactScope = (fontScale >= 1.15f && screenWidthDp < 410) || fontScale >= 1.35f
                        SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
                            SegmentedButton(
                                selected = !snap.restricted,
                                onClick = { onSetAccessScope(false, snap.restrictedRoots) },
                                shape = SegmentedButtonDefaults.itemShape(index = 0, count = 2),
                                icon = {
                                    if (!compactScope) {
                                        SegmentedButtonDefaults.Icon(active = !snap.restricted)
                                    }
                                },
                            ) {
                                Text("完整存储", maxLines = 1, softWrap = false, overflow = TextOverflow.Ellipsis)
                            }
                            SegmentedButton(
                                selected = snap.restricted,
                                onClick = { onSetAccessScope(true, snap.restrictedRoots) },
                                shape = SegmentedButtonDefaults.itemShape(index = 1, count = 2),
                                icon = {
                                    if (!compactScope) {
                                        SegmentedButtonDefaults.Icon(active = snap.restricted)
                                    }
                                },
                            ) {
                                Text(
                                    if (compactScope) "指定目录" else "仅限指定目录",
                                    maxLines = 1,
                                    softWrap = false,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }

                        if (snap.restricted) {
                            if (snap.restrictedRoots.isEmpty()) {
                                Text(
                                    text = "尚未添加允许访问的共享目录，对方当前无法浏览任何目录。",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.error,
                                )
                            } else {
                                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                    snap.restrictedRoots.forEach { path ->
                                        Surface(
                                            shape = RoundedCornerShape(12.dp),
                                            color = MaterialTheme.colorScheme.surfaceContainerLow,
                                            modifier = Modifier.fillMaxWidth(),
                                        ) {
                                            Row(
                                                modifier = Modifier.padding(start = 12.dp, end = 4.dp, top = 4.dp, bottom = 4.dp),
                                                verticalAlignment = Alignment.CenterVertically,
                                            ) {
                                                Icon(
                                                    Icons.Rounded.Folder,
                                                    contentDescription = null,
                                                    tint = MaterialTheme.colorScheme.primary,
                                                    modifier = Modifier.size(18.dp),
                                                )
                                                Spacer(Modifier.width(8.dp))
                                                Text(
                                                    text = FormatUtils.formatDisplayPath(path),
                                                    style = MaterialTheme.typography.bodySmall,
                                                    maxLines = 1,
                                                    overflow = TextOverflow.Ellipsis,
                                                    modifier = Modifier.weight(1f),
                                                )
                                                IconButton(onClick = { onRemoveRestrictedRoot(path) }) {
                                                    Icon(
                                                        Icons.Rounded.Close,
                                                        contentDescription = "移除",
                                                        modifier = Modifier.size(18.dp),
                                                    )
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            FilledTonalButton(
                                onClick = onAddRestrictedRoot,
                                shape = RoundedCornerShape(12.dp),
                            ) {
                                Icon(Icons.Rounded.Add, contentDescription = null, modifier = Modifier.size(16.dp))
                                Spacer(Modifier.width(4.dp))
                                Text("添加共享目录")
                            }
                        }
                    }
                }
            }
        }

        // Transfer Buffer Settings
        item(key = "perf_hdr") { SectionHeader(title = "传输设置") }
        item(key = "perf_card") {
            SfsCard(contentPadding = PaddingValues(16.dp)) {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            modifier = Modifier.weight(1f),
                        ) {
                            Icon(
                                Icons.Rounded.Tune,
                                contentDescription = null,
                                tint = MaterialTheme.colorScheme.primary,
                                modifier = Modifier.size(20.dp),
                            )
                            Text(
                                "传输缓存大小",
                                style = MaterialTheme.typography.bodyMedium,
                                fontWeight = FontWeight.Medium,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Spacer(Modifier.width(8.dp))
                        StatusPill(
                            text = "${sliderVal.roundToInt()} MiB",
                            containerColor = MaterialTheme.colorScheme.primaryContainer,
                            contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
                        )
                    }
                    Slider(
                        value = sliderVal,
                        onValueChange = { sliderVal = it },
                        onValueChangeFinished = {
                            val snapped = ((sliderVal / 8f).roundToInt() * 8).coerceIn(16, 192)
                            sliderVal = snapped.toFloat()
                            onSetBufferMib(snapped)
                        },
                        valueRange = 16f..192f,
                        steps = 21,
                    )
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Text(
                            "16 MiB（省内存）",
                            style = MaterialTheme.typography.labelSmall.tabular(),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.weight(1f),
                        )
                        Text(
                            "192 MiB（满速）",
                            style = MaterialTheme.typography.labelSmall.tabular(),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            textAlign = TextAlign.End,
                            modifier = Modifier.weight(1f),
                        )
                    }
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        BufferPresets.forEach { mib ->
                            FilterChip(
                                selected = sliderVal.roundToInt() == mib,
                                onClick = {
                                    sliderVal = mib.toFloat()
                                    onSetBufferMib(mib)
                                },
                                label = {
                                    Text(
                                        if (mib == 48) "48M 推荐" else "${mib}M",
                                        style = MaterialTheme.typography.labelSmall.tabular(),
                                    )
                                },
                            )
                        }
                    }
                    Text(
                        text = "调大缓存可加快大文件传输速度，内存较小的手机建议保持默认 48 MiB。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }

        // Trusted Peers
        item(key = "trust_hdr") {
            SectionHeader(title = "已信任设备 (${snap.trustedPeers.size})")
        }
        if (snap.trustedPeers.isEmpty()) {
            item(key = "trust_empty") {
                SfsCard(contentPadding = PaddingValues(18.dp)) {
                    Text(
                        text = "暂无已信任设备。配对电脑或其他手机并选择「记住信任」后将显示在此处。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        } else {
            items(snap.trustedPeers, key = { "trust_${it.deviceId}" }) { peer ->
                TrustedPeerRow(
                    peer = peer,
                    busy = snap.outgoingConnect != null,
                    onConnect = { onConnectTrusted(peer.deviceId) },
                    onRequestForget = { pendingForgetPeer = peer },
                )
            }
        }

        // Device Info Footer (clean, user-friendly, no internal engine jargon)
        item(key = "about_hdr") { SectionHeader(title = "本机信息") }
        item(key = "about_card") {
            SfsCard(contentPadding = PaddingValues(16.dp)) {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Icon(
                            Icons.Rounded.Info,
                            contentDescription = null,
                            tint = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.size(18.dp),
                        )
                        Text(
                            text = "传输或同步期间会自动保持屏幕常亮，避免息屏中断任务。",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    if (uiState.hasAllFilesAccess) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            Icon(
                                Icons.Rounded.CheckCircle,
                                contentDescription = null,
                                tint = colors.successFg,
                                modifier = Modifier.size(15.dp),
                            )
                            Text(
                                text = "已开启完整文件访问权限",
                                style = MaterialTheme.typography.labelSmall,
                                color = colors.successFg,
                            )
                        }
                    }
                    Surface(
                        shape = RoundedCornerShape(12.dp),
                        color = MaterialTheme.colorScheme.surfaceContainerLow,
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 48.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .clickable(enabled = snap.deviceId.isNotBlank()) {
                                val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                cm.setPrimaryClip(ClipData.newPlainText("ShadowFileSync ID", snap.deviceId))
                                onCopiedNotice("已复制本机编号")
                            },
                    ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 12.dp, vertical = 12.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Text(
                                text = "本机编号：${snap.deviceId}",
                                style = MaterialTheme.typography.labelSmall,
                                fontFamily = FontFamily.Monospace,
                                color = colors.mutedText,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                                modifier = Modifier.weight(1f),
                            )
                            Icon(
                                Icons.Rounded.ContentCopy,
                                contentDescription = "复制本机编号",
                                tint = colors.mutedText,
                                modifier = Modifier.size(14.dp),
                            )
                        }
                    }
                }
            }
        }

        item(key = "bottom_pad") { Spacer(Modifier.height(16.dp)) }
    }

    pendingForgetPeer?.let { peer ->
        AlertDialog(
            onDismissRequest = { pendingForgetPeer = null },
            title = { Text("移除设备信任？") },
            text = { Text("确定移除「${peer.name}」的信任记录吗？下次重新连接时需要再次核对 6 位验证码。") },
            confirmButton = {
                Button(
                    onClick = {
                        onForgetTrusted(peer.deviceId)
                        pendingForgetPeer = null
                    },
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                ) { Text("确认移除") }
            },
            dismissButton = {
                TextButton(onClick = { pendingForgetPeer = null }) { Text("取消") }
            },
        )
    }
}

@Composable
private fun SettingSwitchRow(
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

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun TrustedPeerRow(
    peer: TrustedPeer,
    busy: Boolean,
    onConnect: () -> Unit,
    onRequestForget: () -> Unit,
) {
    val colors = LocalSfsColors.current
    SfsCard(contentPadding = PaddingValues(14.dp)) {
        Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                DeviceAvatar(
                    os = peer.os,
                    form = peer.form,
                    tint = if (peer.online) colors.successFg else MaterialTheme.colorScheme.secondary,
                    containerColor = if (peer.online) colors.successBg
                    else MaterialTheme.colorScheme.surfaceContainerHigh,
                )
                Column(modifier = Modifier.weight(1f)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = peer.name,
                            style = MaterialTheme.typography.titleSmall,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        if (peer.connected) {
                            StatusPill(
                                text = "已连接",
                                containerColor = colors.successBg,
                                contentColor = colors.successFg,
                            )
                        } else if (peer.online) {
                            StatusPill(
                                text = "在线",
                                containerColor = colors.successBg,
                                contentColor = colors.successFg,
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
                        if (peer.lastAddr.isNotBlank()) {
                            Text(
                                text = peer.lastAddr,
                                style = MaterialTheme.typography.bodySmall.tabular(),
                                fontFamily = FontFamily.Monospace,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }
            }

            FlowRow(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                TextButton(onClick = onRequestForget) {
                    Icon(
                        Icons.Rounded.DeleteOutline,
                        contentDescription = null,
                        tint = MaterialTheme.colorScheme.error,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(Modifier.width(4.dp))
                    Text(
                        "移除信任",
                        color = MaterialTheme.colorScheme.error,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                if (!peer.connected) {
                    FilledTonalButton(
                        onClick = onConnect,
                        enabled = !busy,
                        shape = RoundedCornerShape(12.dp),
                        contentPadding = PaddingValues(horizontal = 14.dp, vertical = 8.dp),
                    ) {
                        Icon(Icons.Rounded.Link, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("直接重连", maxLines = 1, softWrap = false, overflow = TextOverflow.Ellipsis)
                    }
                }
            }
        }
    }
}
