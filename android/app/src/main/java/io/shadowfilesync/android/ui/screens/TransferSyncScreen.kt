package io.shadowfilesync.android.ui.screens

import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ErrorOutline
import androidx.compose.material.icons.rounded.WarningAmber
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.shadowfilesync.android.nativebridge.ActiveJob
import io.shadowfilesync.android.nativebridge.SavedSyncTask
import io.shadowfilesync.android.ui.components.FormatUtils
import io.shadowfilesync.android.ui.components.SfsCard
import io.shadowfilesync.android.ui.components.StatusPill
import io.shadowfilesync.android.ui.components.StoragePermissionBanner
import io.shadowfilesync.android.ui.theme.LocalSfsColors
import io.shadowfilesync.android.ui.theme.tabular
import io.shadowfilesync.android.viewmodel.AppUiState

@Composable
fun TransferSyncScreen(
    uiState: AppUiState,
    onRequestStoragePermission: () -> Unit,
    onStartNewWizard: () -> Unit,
    onOpenSavedTask: (SavedSyncTask, Boolean) -> Unit,
    onDeleteSavedTask: (String) -> Unit,
    onCancelJob: () -> Unit,
    onClearJob: () -> Unit,
) {
    val sessions = uiState.snapshot.activeSessions
    val job = uiState.snapshot.activeJob
    val jobRunning = job?.running == true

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

        if (job != null) {
            item(key = "active_job") {
                ActiveJobCard(
                    job = job,
                    onCancel = onCancelJob,
                    onDismiss = onClearJob,
                )
            }
        }

        item(key = "sync_home") {
            SyncHomeContent(
                savedTasks = uiState.savedTasks,
                sessions = sessions,
                busy = jobRunning,
                onStartNew = onStartNewWizard,
                onRunTask = { onOpenSavedTask(it, true) },
                onEditTask = { onOpenSavedTask(it, false) },
                onDeleteTask = onDeleteSavedTask,
            )
        }

        item(key = "bottom_pad") { Spacer(Modifier.height(16.dp)) }
    }
}

@Composable
private fun ActiveJobCard(
    job: ActiveJob,
    onCancel: () -> Unit,
    onDismiss: () -> Unit,
) {
    val colors = LocalSfsColors.current
    val skippedCount = job.summary?.skippedCount ?: 0L
    val completedWithWarnings = job.completed && skippedCount > 0L
    var showAllJobWarnings by remember(job.jobId) { mutableStateOf(false) }
    val baseTitle = when (job.kind) {
        "local-sync" -> if (job.running) "正在同步本地文件夹" else if (job.failed) "本地同步失败" else "本地同步完成"
        else -> if (job.running) "正在同步文件夹" else if (job.failed) "同步失败" else "同步完成"
    }
    val title = if (completedWithWarnings) "$baseTitle（跳过 $skippedCount 项）" else baseTitle

    if (job.failed && !job.running) {
        var expanded by remember(job.jobId) { mutableStateOf(false) }
        val errText = job.error.ifBlank { "操作意外中止" }
        SfsCard(
            containerColor = MaterialTheme.colorScheme.surface,
            borderColor = colors.dangerFg.copy(alpha = 0.28f),
            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 10.dp),
            modifier = Modifier
                .clip(RoundedCornerShape(16.dp))
                .clickable { expanded = !expanded },
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(30.dp)
                        .clip(RoundedCornerShape(9.dp))
                        .background(colors.dangerBg),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        Icons.Rounded.ErrorOutline,
                        contentDescription = null,
                        tint = colors.dangerFg,
                        modifier = Modifier.size(17.dp),
                    )
                }
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    Text(
                        text = title,
                        style = MaterialTheme.typography.titleSmall,
                        color = colors.dangerFg,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = errText,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = if (expanded) 12 else 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                IconButton(
                    onClick = onDismiss,
                    modifier = Modifier.size(30.dp),
                ) {
                    Icon(
                        Icons.Rounded.Close,
                        contentDescription = "关闭",
                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.size(16.dp),
                    )
                }
            }
        }
        return
    }

    val containerColor = if (completedWithWarnings) {
        colors.warningBg.copy(alpha = 0.55f)
    } else {
        MaterialTheme.colorScheme.surface
    }
    val borderColor = when {
        completedWithWarnings -> colors.warningFg.copy(alpha = 0.28f)
        job.completed -> colors.successFg.copy(alpha = 0.28f)
        else -> MaterialTheme.colorScheme.primary.copy(alpha = 0.35f)
    }

    SfsCard(
        containerColor = containerColor,
        borderColor = borderColor,
        contentPadding = PaddingValues(16.dp),
    ) {
        Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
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
                    when {
                        job.running -> CircularProgressIndicator(modifier = Modifier.size(18.dp), strokeWidth = 2.2.dp)
                        completedWithWarnings -> Icon(Icons.Rounded.WarningAmber, contentDescription = null, tint = colors.warningFg)
                        else -> Icon(Icons.Rounded.CheckCircle, contentDescription = null, tint = colors.successFg)
                    }
                    Text(
                        text = title,
                        style = MaterialTheme.typography.titleMedium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                if (!job.running) {
                    IconButton(onClick = onDismiss, modifier = Modifier.size(30.dp)) {
                        Icon(Icons.Rounded.Close, contentDescription = "关闭", modifier = Modifier.size(18.dp))
                    }
                }
            }

            if (job.running) {
                val metadataOnly = job.bytesTotal == 0L && job.itemsTotal > 0L
                val rawProgress = when {
                    job.bytesTotal > 0L -> (job.bytesDone.toFloat() / job.bytesTotal.toFloat()).coerceIn(0f, 1f)
                    job.itemsTotal > 0L -> (job.itemsDone.toFloat() / job.itemsTotal.toFloat()).coerceIn(0f, 1f)
                    else -> null
                }
                if (rawProgress != null) {
                    val animProgress by animateFloatAsState(targetValue = rawProgress, label = "sync_prog")
                    LinearProgressIndicator(
                        progress = { animProgress },
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(7.dp)
                            .clip(RoundedCornerShape(999.dp)),
                        strokeCap = StrokeCap.Round,
                    )
                } else {
                    LinearProgressIndicator(
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(7.dp)
                            .clip(RoundedCornerShape(999.dp)),
                        strokeCap = StrokeCap.Round,
                    )
                }

                val pctText = rawProgress?.let { "${(it * 100).toInt()}%" }
                val eta = FormatUtils.formatEta(job.bytesTotal - job.bytesDone, job.speedBps)
                val fpsText = FormatUtils.formatFilesPerSec(job.filesPerSec)

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.Bottom,
                ) {
                    Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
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
                                style = MaterialTheme.typography.titleLarge.tabular(),
                                color = MaterialTheme.colorScheme.primary,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            if (fpsText.isNotEmpty()) {
                                Text(
                                    text = fpsText,
                                    style = MaterialTheme.typography.labelMedium.tabular(),
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                    modifier = Modifier.padding(bottom = 2.dp),
                                )
                            }
                        }
                        val subStats = if (metadataOnly) {
                            "已完成 ${job.itemsDone} / ${job.itemsTotal} 项"
                        } else {
                            buildString {
                                append("${FormatUtils.formatBytes(job.bytesDone)} / ${FormatUtils.formatBytes(job.bytesTotal)}")
                                if (eta != null) append("（剩余 $eta）")
                            }
                        }
                        Text(
                            text = subStats,
                            style = MaterialTheme.typography.labelMedium.tabular(),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    if (pctText != null) {
                        Spacer(Modifier.width(8.dp))
                        StatusPill(
                            text = pctText,
                            containerColor = MaterialTheme.colorScheme.primaryContainer,
                            contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
                        )
                    }
                }

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Column(
                        modifier = Modifier.weight(1f),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        if (job.currentFile.isNotBlank()) {
                            Row(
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
                        Text(
                            text = "进度 ${job.itemsDone} / ${job.itemsTotal} 项",
                            style = MaterialTheme.typography.labelSmall.tabular(),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Spacer(Modifier.width(10.dp))
                    OutlinedButton(
                        onClick = onCancel,
                        shape = RoundedCornerShape(12.dp),
                        contentPadding = PaddingValues(horizontal = 14.dp, vertical = 8.dp),
                    ) {
                        Text("取消", color = MaterialTheme.colorScheme.error, maxLines = 1, softWrap = false)
                    }
                }
            } else if (job.completed && job.summary != null) {
                val s = job.summary
                Text(
                    text = "已同步 ${s.filesTransferred} 个文件（${FormatUtils.formatBytes(s.bytesTransferred)}）" +
                        (if (s.dirsCreated > 0) "，创建 ${s.dirsCreated} 个文件夹" else "") +
                        (if (s.itemsDeleted > 0) "，清理 ${s.itemsDeleted} 项" else "") +
                        (if (s.skippedCount > 0) "，跳过 ${s.skippedCount} 项" else ""),
                    style = MaterialTheme.typography.bodyMedium.tabular(),
                    color = if (s.skippedCount > 0) colors.warningFg else colors.successFg,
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
                        style = MaterialTheme.typography.labelSmall.tabular(),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                if (s.warnings.isNotEmpty()) {
                    val shown = if (showAllJobWarnings) s.warnings else s.warnings.take(3)
                    Surface(
                        shape = RoundedCornerShape(10.dp),
                        color = MaterialTheme.colorScheme.surfaceContainerLow,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                            verticalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            shown.forEachIndexed { idx, w ->
                                Text(
                                    text = "${idx + 1}. $w",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            if (showAllJobWarnings && s.skippedCount > s.warnings.size) {
                                Text(
                                    text = "仅记录前 ${s.warnings.size} 条，其余 ${s.skippedCount - s.warnings.size} 项已省略",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                            if (s.warnings.size > 3) {
                                TextButton(
                                    onClick = { showAllJobWarnings = !showAllJobWarnings },
                                    contentPadding = PaddingValues(horizontal = 4.dp, vertical = 0.dp),
                                ) {
                                    Text(
                                        when {
                                            showAllJobWarnings -> "收起跳过明细"
                                            s.skippedCount > s.warnings.size ->
                                                "展开查看前 ${s.warnings.size} 条（共跳过 ${s.skippedCount} 项）"
                                            else ->
                                                "展开查看全部 ${s.warnings.size} 条跳过明细"
                                        },
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
