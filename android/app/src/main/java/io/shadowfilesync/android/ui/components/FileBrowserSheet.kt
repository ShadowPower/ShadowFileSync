package io.shadowfilesync.android.ui.components

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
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
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.automirrored.rounded.InsertDriveFile
import androidx.compose.material.icons.automirrored.rounded.KeyboardArrowRight
import androidx.compose.material.icons.rounded.AudioFile
import androidx.compose.material.icons.rounded.Check
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.CreateNewFolder
import androidx.compose.material.icons.rounded.Description
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.FolderZip
import androidx.compose.material.icons.rounded.Image
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.MoreVert
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.SelectAll
import androidx.compose.material.icons.rounded.Storage
import androidx.compose.material.icons.rounded.VideoFile
import androidx.compose.material.icons.rounded.Visibility
import androidx.compose.material.icons.rounded.VisibilityOff
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.painter.Painter
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.rememberVectorPainter
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.shadowfilesync.android.nativebridge.DirEntry
import io.shadowfilesync.android.ui.theme.LocalSfsColors
import io.shadowfilesync.android.ui.theme.tabular
import io.shadowfilesync.android.viewmodel.BrowserState
import io.shadowfilesync.android.viewmodel.BrowserTarget
import java.util.Locale

private const val ICON_FOLDER = 0
private const val ICON_IMAGE = 1
private const val ICON_VIDEO = 2
private const val ICON_AUDIO = 3
private const val ICON_ARCHIVE = 4
private const val ICON_DOC = 5
private const val ICON_OTHER = 6

@Immutable
private data class BrowserRowModel(
    val key: String,
    val name: String,
    val isDir: Boolean,
    val readable: Boolean,
    val iconKind: Int,
    val metaText: String,
)

private fun classifyIconKind(entry: DirEntry): Int {
    if (entry.isDir) return ICON_FOLDER
    val dot = entry.name.lastIndexOf('.')
    if (dot < 0 || dot == entry.name.lastIndex) return ICON_OTHER
    return when (entry.name.substring(dot + 1).lowercase(Locale.ROOT)) {
        "jpg", "jpeg", "png", "webp", "heic", "heif", "gif", "avif", "dng" -> ICON_IMAGE
        "mp4", "mkv", "mov", "avi", "webm", "m4v" -> ICON_VIDEO
        "mp3", "flac", "wav", "aac", "ogg", "m4a", "opus" -> ICON_AUDIO
        "zip", "7z", "rar", "tar", "gz", "zst", "apk", "aab" -> ICON_ARCHIVE
        "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "json" -> ICON_DOC
        else -> ICON_OTHER
    }
}

@Composable
fun FileBrowserDialog(
    state: BrowserState,
    onDismiss: () -> Unit,
    onNavigate: (path: String, bypassCache: Boolean) -> Unit,
    onRetry: () -> Unit,
    onToggleHidden: () -> Unit,
    onSearchChange: (String) -> Unit,
    onToggleSelect: (String) -> Unit,
    onSelectAll: () -> Unit,
    onCreateFolder: (String) -> Unit,
    onConfirm: () -> Unit,
    onConsumeNotice: () -> Unit,
) {
    var showNewFolderDialog by remember { mutableStateOf(false) }
    var showOverflowMenu by remember { mutableStateOf(false) }
    var searchExpanded by remember { mutableStateOf(false) }
    val snackbarHostState = remember { SnackbarHostState() }
    val pathScroll = rememberScrollState()
    val listState = rememberLazyListState()
    val keyboard = LocalSoftwareKeyboardController.current

    val canCreateFolder = !state.loading &&
        state.error == null &&
        state.roots?.readOnly != true &&
        state.target != BrowserTarget.PULL_REMOTE_ITEMS &&
        state.currentPath.isNotBlank()

    val q = state.searchQuery.trim()
    // Precompute immutable row models ONCE per page/search change -> zero string/extension/byte
    // allocations during scroll so 120fps scrolling never drops frames!
    val rowModels = remember(state.page, q) {
        val raw = state.page?.entries.orEmpty()
        val out = ArrayList<BrowserRowModel>(raw.size)
        for (e in raw) {
            if (q.isNotEmpty() && !e.name.contains(q, ignoreCase = true)) continue
            out.add(
                BrowserRowModel(
                    key = if (e.isDir) "d:${e.name}" else "f:${e.name}",
                    name = e.name,
                    isDir = e.isDir,
                    readable = e.readable,
                    iconKind = classifyIconKind(e),
                    metaText = when {
                        !e.readable -> "无访问权限"
                        e.isDir -> "文件夹"
                        else -> FormatUtils.formatBytes(e.size)
                    },
                ),
            )
        }
        out
    }
    val allVisibleSelected = remember(rowModels, state.selectedNames, state.multiSelect) {
        if (!state.multiSelect) return@remember false
        var hasAny = false
        for (r in rowModels) {
            if (r.readable) {
                hasAny = true
                if (r.name !in state.selectedNames) return@remember false
            }
        }
        hasAny
    }

    val roots = state.roots
    val volumeItems = remember(roots) {
        roots?.volumes.orEmpty().distinctBy { it.path }
    }
    val quickItems = remember(roots, volumeItems) {
        if (roots == null || (roots.restricted && volumeItems.isNotEmpty())) {
            emptyList()
        } else {
            val volPaths = volumeItems.mapTo(HashSet()) { it.path }
            roots.quick.distinctBy { it.path }.filterNot { it.path in volPaths }
        }
    }
    val hasQuickBar = quickItems.isNotEmpty() || volumeItems.isNotEmpty()

    LaunchedEffect(state.currentPath) {
        pathScroll.scrollTo(pathScroll.maxValue)
        listState.scrollToItem(0)
    }

    LaunchedEffect(state.notice) {
        val msg = state.notice
        if (!msg.isNullOrBlank()) {
            snackbarHostState.showSnackbar(msg)
            onConsumeNotice()
        }
    }

    // Stable item-click handler (avoids allocating a new lambda per row during LazyColumn scroll)
    val onRowClick = remember(state.currentPath, state.multiSelect, onNavigate, onToggleSelect) {
        { row: BrowserRowModel ->
            if (row.isDir) {
                val base = state.currentPath.trimEnd('/')
                val next = if (base.isEmpty()) "/${row.name}" else "$base/${row.name}"
                onNavigate(next, false)
            } else if (state.multiSelect) {
                onToggleSelect(row.name)
            }
        }
    }

    val barAndCutout = WindowInsets.systemBars.union(WindowInsets.displayCutout)
    val handleBack: () -> Unit = {
        val parent = state.page?.parentPath
        when {
            searchExpanded || state.searchQuery.isNotEmpty() -> {
                if (state.searchQuery.isNotEmpty()) onSearchChange("")
                searchExpanded = false
            }
            state.error != null &&
                state.lastAttemptedPath != null &&
                state.lastAttemptedPath == parent ->
                onDismiss()
            state.error != null &&
                state.currentPath.isNotBlank() &&
                state.lastAttemptedPath != state.currentPath ->
                onNavigate(state.currentPath, false)
            state.error != null ->
                onDismiss()
            parent != null ->
                onNavigate(parent, false)
            else ->
                onDismiss()
        }
    }

    BackHandler(enabled = !showNewFolderDialog, onBack = handleBack)

    // Cache VectorPainters ONCE outside LazyColumn so 120Hz scrolling allocates 0 painters!
    val folderPainter = rememberVectorPainter(Icons.Rounded.Folder)
    val imagePainter = rememberVectorPainter(Icons.Rounded.Image)
    val videoPainter = rememberVectorPainter(Icons.Rounded.VideoFile)
    val audioPainter = rememberVectorPainter(Icons.Rounded.AudioFile)
    val archivePainter = rememberVectorPainter(Icons.Rounded.FolderZip)
    val docPainter = rememberVectorPainter(Icons.Rounded.Description)
    val filePainter = rememberVectorPainter(Icons.AutoMirrored.Rounded.InsertDriveFile)
    val chevronPainter = rememberVectorPainter(Icons.AutoMirrored.Rounded.KeyboardArrowRight)

    // Pre-resolve theme colors once outside LazyColumn to avoid CompositionLocal lookups per row
    val primaryColor = MaterialTheme.colorScheme.primary
    val primaryContainer = MaterialTheme.colorScheme.primaryContainer
    val onSurface = MaterialTheme.colorScheme.onSurface
    val onSurfaceVariant = MaterialTheme.colorScheme.onSurfaceVariant
    val surfaceColor = MaterialTheme.colorScheme.surface
    val outlineVariant = MaterialTheme.colorScheme.outlineVariant
    val sfsColors = LocalSfsColors.current

    // Direct Column layout (no Scaffold SubcomposeLayout overhead!) for locked 120Hz scrolling
    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background)
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClick = {},
            ),
    ) {
        Column(modifier = Modifier.fillMaxSize()) {
            // Top Bar
            Surface(color = surfaceColor) {
                Column(
                    modifier = Modifier.windowInsetsPadding(
                        barAndCutout.only(
                            WindowInsetsSides.Top + WindowInsetsSides.Horizontal,
                        ),
                    ),
                ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 6.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            IconButton(onClick = onDismiss) {
                                Icon(Icons.Rounded.Close, contentDescription = "关闭")
                            }
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    text = state.title,
                                    style = MaterialTheme.typography.titleMedium,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                val subtitle = if (state.remoteDeviceId != null) {
                                    "远程设备：${state.roots?.deviceName.orEmpty()}"
                                } else {
                                    "本机存储"
                                }
                                Text(
                                    text = subtitle,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = onSurfaceVariant,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            IconButton(
                                onClick = {
                                    if (searchExpanded && state.searchQuery.isNotEmpty()) {
                                        onSearchChange("")
                                    }
                                    searchExpanded = !searchExpanded
                                },
                            ) {
                                Icon(
                                    Icons.Rounded.Search,
                                    contentDescription = "筛选当前目录",
                                    tint = if (searchExpanded || state.searchQuery.isNotEmpty()) {
                                        primaryColor
                                    } else {
                                        onSurfaceVariant
                                    },
                                )
                            }
                            if (state.multiSelect) {
                                IconButton(onClick = onSelectAll) {
                                    Icon(
                                        Icons.Rounded.SelectAll,
                                        contentDescription = "全选",
                                        tint = if (allVisibleSelected) primaryColor else onSurfaceVariant,
                                    )
                                }
                            } else if (canCreateFolder) {
                                IconButton(onClick = { showNewFolderDialog = true }) {
                                    Icon(Icons.Rounded.CreateNewFolder, contentDescription = "新建文件夹")
                                }
                            }
                            Box {
                                IconButton(onClick = { showOverflowMenu = true }) {
                                    Icon(Icons.Rounded.MoreVert, contentDescription = "更多操作")
                                }
                                DropdownMenu(
                                    expanded = showOverflowMenu,
                                    onDismissRequest = { showOverflowMenu = false },
                                ) {
                                    if (state.multiSelect && canCreateFolder) {
                                        DropdownMenuItem(
                                            text = { Text("新建文件夹") },
                                            leadingIcon = { Icon(Icons.Rounded.CreateNewFolder, contentDescription = null) },
                                            onClick = {
                                                showOverflowMenu = false
                                                showNewFolderDialog = true
                                            },
                                        )
                                    }
                                    DropdownMenuItem(
                                        text = { Text(if (state.showHidden) "隐藏系统/点文件" else "显示隐藏文件") },
                                        leadingIcon = {
                                            Icon(
                                                if (state.showHidden) Icons.Rounded.VisibilityOff else Icons.Rounded.Visibility,
                                                contentDescription = null,
                                            )
                                        },
                                        onClick = {
                                            showOverflowMenu = false
                                            onToggleHidden()
                                        },
                                    )
                                    DropdownMenuItem(
                                        text = { Text("刷新当前目录") },
                                        leadingIcon = { Icon(Icons.Rounded.Refresh, contentDescription = null) },
                                        onClick = {
                                            showOverflowMenu = false
                                            if (state.currentPath.isNotBlank()) {
                                                onNavigate(state.currentPath, true)
                                            } else {
                                                onRetry()
                                            }
                                        },
                                    )
                                }
                            }
                        }

                        // Current path & Back to parent bar
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 12.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            val canReturnToPrev = state.error != null &&
                                state.currentPath.isNotBlank() &&
                                state.lastAttemptedPath != state.currentPath
                            val upTarget = if (canReturnToPrev) state.currentPath else state.page?.parentPath
                            val displayPath = if (state.error != null && !state.lastAttemptedPath.isNullOrBlank()) {
                                state.lastAttemptedPath
                            } else {
                                state.currentPath
                            }
                            Surface(
                                shape = RoundedCornerShape(10.dp),
                                color = MaterialTheme.colorScheme.surfaceContainer,
                                modifier = Modifier
                                    .heightIn(min = 38.dp)
                                    .clip(RoundedCornerShape(10.dp))
                                    .clickable(enabled = upTarget != null) {
                                        if (upTarget != null) onNavigate(upTarget, false)
                                    },
                            ) {
                                Row(
                                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Icon(
                                        Icons.AutoMirrored.Rounded.ArrowBack,
                                        contentDescription = "上级目录",
                                        modifier = Modifier.size(16.dp),
                                        tint = if (upTarget != null) primaryColor else sfsColors.mutedText,
                                    )
                                    Spacer(Modifier.width(4.dp))
                                    Text(
                                        if (canReturnToPrev) "返回" else "上级",
                                        style = MaterialTheme.typography.labelMedium,
                                        color = if (upTarget != null) primaryColor else sfsColors.mutedText,
                                        maxLines = 1,
                                        softWrap = false,
                                    )
                                }
                            }
                            Spacer(Modifier.width(10.dp))
                            Text(
                                text = displayPath.ifBlank { "加载中…" },
                                style = MaterialTheme.typography.bodySmall,
                                color = if (state.error != null) MaterialTheme.colorScheme.error else onSurfaceVariant,
                                maxLines = 1,
                                softWrap = false,
                                modifier = Modifier
                                    .weight(1f)
                                    .horizontalScroll(pathScroll),
                            )
                        }

                        if (searchExpanded || state.searchQuery.isNotEmpty()) {
                            OutlinedTextField(
                                value = state.searchQuery,
                                onValueChange = onSearchChange,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(horizontal = 14.dp, vertical = 6.dp),
                                placeholder = {
                                    Text(
                                        "筛选当前目录",
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                },
                                leadingIcon = { Icon(Icons.Rounded.Search, contentDescription = null) },
                                trailingIcon = {
                                    if (state.searchQuery.isNotEmpty()) {
                                        IconButton(onClick = { onSearchChange("") }) {
                                            Icon(Icons.Rounded.Close, contentDescription = "清除")
                                        }
                                    }
                                },
                                singleLine = true,
                                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                                keyboardActions = KeyboardActions(onSearch = { keyboard?.hide() }),
                                shape = RoundedCornerShape(12.dp),
                            )
                        }

                        // Pinned quick-locations strip OUTSIDE LazyColumn (zero nested LazyRow measure overhead!)
                        if (hasQuickBar) {
                            LazyRow(
                                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                items(quickItems, key = { "q_${it.path}" }) { quickLoc ->
                                    val active = state.currentPath == quickLoc.path
                                    QuickLocationPill(
                                        label = quickLoc.label,
                                        selected = active,
                                        icon = null,
                                        onClick = { onNavigate(quickLoc.path, false) },
                                    )
                                }
                                items(volumeItems, key = { "v_${it.path}" }) { vol ->
                                    val active = state.currentPath == vol.path
                                    val label = remember(vol.name, vol.freeBytes) {
                                        if (vol.freeBytes > 0L) {
                                            "${vol.name} (${FormatUtils.formatBytes(vol.freeBytes)})"
                                        } else {
                                            vol.name
                                        }
                                    }
                                    QuickLocationPill(
                                        label = label,
                                        selected = active,
                                        icon = Icons.Rounded.Storage,
                                        onClick = { onNavigate(vol.path, false) },
                                    )
                                }
                            }
                        }

                        HorizontalDivider(thickness = 0.5.dp, color = outlineVariant)
                }
            }

            // Main scrollable body (takes remaining viewport directly, zero SubcomposeLayout)
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f)
                    .windowInsetsPadding(
                        barAndCutout.only(WindowInsetsSides.Horizontal),
                    ),
            ) {
                when {
                    state.loading -> {
                        Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                            CircularProgressIndicator()
                        }
                    }
                    state.error != null -> {
                        Column(
                            modifier = Modifier
                                .fillMaxSize()
                                .padding(24.dp),
                            verticalArrangement = Arrangement.Center,
                            horizontalAlignment = Alignment.CenterHorizontally,
                        ) {
                            Text(
                                text = state.error,
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.error,
                                textAlign = TextAlign.Center,
                            )
                            Spacer(Modifier.height(14.dp))
                            Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                                if (state.currentPath.isNotBlank() &&
                                    state.lastAttemptedPath != state.currentPath
                                ) {
                                    OutlinedButton(
                                        onClick = { onNavigate(state.currentPath, false) },
                                        shape = RoundedCornerShape(12.dp),
                                    ) {
                                        Text("返回原目录")
                                    }
                                }
                                Button(onClick = onRetry, shape = RoundedCornerShape(12.dp)) {
                                    Text("重试")
                                }
                            }
                        }
                    }
                    rowModels.isEmpty() -> {
                        Box(
                            modifier = Modifier
                                .fillMaxSize()
                                .padding(24.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = if (q.isEmpty()) "此目录为空" else "未找到匹配「$q」的项目",
                                style = MaterialTheme.typography.bodyMedium,
                                color = onSurfaceVariant,
                                textAlign = TextAlign.Center,
                            )
                        }
                    }
                    else -> {
                        val selectedBg = primaryContainer.copy(alpha = 0.4f)
                        val bodyMediumStyle = MaterialTheme.typography.bodyMedium
                        val metaTextStyle = MaterialTheme.typography.labelSmall.tabular()
                        LazyColumn(
                            state = listState,
                            modifier = Modifier.fillMaxSize(),
                            contentPadding = PaddingValues(vertical = 2.dp),
                        ) {
                            if (state.page?.truncated == true) {
                                item(key = "truncated_notice", contentType = 2) {
                                    Surface(
                                        shape = RoundedCornerShape(12.dp),
                                        color = sfsColors.infoBg,
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .padding(horizontal = 14.dp, vertical = 6.dp),
                                    ) {
                                        Row(
                                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                                        ) {
                                            Icon(
                                                Icons.Rounded.Info,
                                                contentDescription = null,
                                                tint = sfsColors.infoFg,
                                                modifier = Modifier.size(16.dp),
                                            )
                                            Text(
                                                text = "目录项目较多，已显示前 ${state.page.entries.size} 项，可使用上方筛选查找",
                                                style = MaterialTheme.typography.bodySmall,
                                                color = sfsColors.infoFg,
                                            )
                                        }
                                    }
                                }
                            }
                            items(
                                items = rowModels,
                                key = { it.key },
                                contentType = { if (it.isDir) 0 else 1 },
                            ) { row ->
                                val selected = state.multiSelect && row.name in state.selectedNames
                                val painter = when (row.iconKind) {
                                    ICON_FOLDER -> folderPainter
                                    ICON_IMAGE -> imagePainter
                                    ICON_VIDEO -> videoPainter
                                    ICON_AUDIO -> audioPainter
                                    ICON_ARCHIVE -> archivePainter
                                    ICON_DOC -> docPainter
                                    else -> filePainter
                                }
                                BrowserEntryRow(
                                    row = row,
                                    iconPainter = painter,
                                    chevronPainter = chevronPainter,
                                    multiSelect = state.multiSelect,
                                    selected = selected,
                                    surfaceColor = if (selected) selectedBg else surfaceColor,
                                    primaryColor = primaryColor,
                                    onSurface = onSurface,
                                    onSurfaceVariant = onSurfaceVariant,
                                    successFg = sfsColors.successFg,
                                    warningFg = sfsColors.warningFg,
                                    infoFg = sfsColors.infoFg,
                                    dividerColor = outlineVariant,
                                    nameTextStyle = bodyMediumStyle,
                                    metaTextStyle = metaTextStyle,
                                    onToggleSelect = onToggleSelect,
                                    onRowClick = onRowClick,
                                )
                            }
                        }
                    }
                }
            }

            // Bottom Bar
            Surface(color = surfaceColor) {
                Column {
                    HorizontalDivider(thickness = 0.5.dp, color = outlineVariant)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .windowInsetsPadding(
                                barAndCutout
                                    .only(WindowInsetsSides.Bottom + WindowInsetsSides.Horizontal)
                                    .union(WindowInsets.ime),
                            )
                            .padding(horizontal = 16.dp, vertical = 12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            if (state.pickFolder) {
                                Text(
                                    text = "将使用当前目录",
                                    style = MaterialTheme.typography.labelMedium,
                                    color = onSurfaceVariant,
                                )
                                Text(
                                    text = FormatUtils.formatDisplayPath(state.currentPath).ifBlank { "—" },
                                    style = MaterialTheme.typography.bodySmall,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    fontWeight = FontWeight.Medium,
                                )
                            } else {
                                Text(
                                    text = "已选 ${state.selectedNames.size} 项",
                                    style = MaterialTheme.typography.titleSmall.tabular(),
                                    color = primaryColor,
                                )
                                Text(
                                    text = "点文件夹进入，勾选框可多选",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = onSurfaceVariant,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        Spacer(Modifier.width(12.dp))
                        Button(
                            onClick = onConfirm,
                            enabled = !state.loading &&
                                state.error == null &&
                                state.currentPath.isNotBlank() &&
                                (state.pickFolder || state.selectedNames.isNotEmpty()),
                            shape = RoundedCornerShape(14.dp),
                            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 12.dp),
                        ) {
                            Icon(Icons.Rounded.Check, contentDescription = null, modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(6.dp))
                            Text(
                                if (state.pickFolder) "选择此目录" else "确认 (${state.selectedNames.size})",
                                maxLines = 1,
                                softWrap = false,
                            )
                        }
                    }
                }
            }
        }

        SnackbarHost(
            hostState = snackbarHostState,
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .windowInsetsPadding(barAndCutout.only(WindowInsetsSides.Bottom))
                .padding(bottom = 72.dp),
        )
    }

    if (showNewFolderDialog) {
        var folderName by remember { mutableStateOf("") }
        val focusRequester = remember { FocusRequester() }
        LaunchedEffect(Unit) { focusRequester.requestFocus() }

        val submitFolder = {
            if (folderName.trim().isNotEmpty()) {
                onCreateFolder(folderName)
                showNewFolderDialog = false
            }
        }

        AlertDialog(
            onDismissRequest = { showNewFolderDialog = false },
            title = { Text("新建文件夹") },
            text = {
                OutlinedTextField(
                    value = folderName,
                    onValueChange = { folderName = it },
                    placeholder = { Text("输入文件夹名称") },
                    singleLine = true,
                    shape = RoundedCornerShape(12.dp),
                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done),
                    keyboardActions = KeyboardActions(onDone = { submitFolder() }),
                    modifier = Modifier
                        .fillMaxWidth()
                        .focusRequester(focusRequester),
                )
            },
            confirmButton = {
                Button(
                    onClick = submitFolder,
                    enabled = folderName.trim().isNotEmpty(),
                ) {
                    Text("创建")
                }
            },
            dismissButton = {
                TextButton(onClick = { showNewFolderDialog = false }) { Text("取消") }
            },
        )
    }
}

@Composable
private fun QuickLocationPill(
    label: String,
    selected: Boolean,
    icon: ImageVector?,
    onClick: () -> Unit,
) {
    Surface(
        shape = RoundedCornerShape(999.dp),
        color = if (selected) {
            MaterialTheme.colorScheme.primary
        } else {
            MaterialTheme.colorScheme.surfaceContainerLow
        },
        border = if (selected) null else BorderStroke(0.5.dp, LocalSfsColors.current.cardBorder),
        modifier = Modifier
            .clip(RoundedCornerShape(999.dp))
            .clickable(onClick = onClick),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 11.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            if (icon != null) {
                Icon(
                    imageVector = icon,
                    contentDescription = null,
                    tint = if (selected) MaterialTheme.colorScheme.onPrimary
                    else MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.size(14.dp),
                )
            }
            Text(
                text = label,
                style = MaterialTheme.typography.labelMedium,
                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                color = if (selected) MaterialTheme.colorScheme.onPrimary
                else MaterialTheme.colorScheme.onSurface,
                maxLines = 1,
                softWrap = false,
            )
        }
    }
}

private val VideoTint = Color(0xFF7C3AED)
private val ArchiveTint = Color(0xFFDB2777)
private val RowIconShape = RoundedCornerShape(10.dp)

@Composable
private fun BrowserEntryRow(
    row: BrowserRowModel,
    iconPainter: Painter,
    chevronPainter: Painter,
    multiSelect: Boolean,
    selected: Boolean,
    surfaceColor: Color,
    primaryColor: Color,
    onSurface: Color,
    onSurfaceVariant: Color,
    successFg: Color,
    warningFg: Color,
    infoFg: Color,
    dividerColor: Color,
    nameTextStyle: androidx.compose.ui.text.TextStyle,
    metaTextStyle: androidx.compose.ui.text.TextStyle,
    onToggleSelect: (String) -> Unit,
    onRowClick: (BrowserRowModel) -> Unit,
) {
    val baseTint: Color = when (row.iconKind) {
        ICON_FOLDER -> primaryColor
        ICON_IMAGE -> successFg
        ICON_VIDEO -> VideoTint
        ICON_AUDIO -> warningFg
        ICON_ARCHIVE -> ArchiveTint
        ICON_DOC -> infoFg
        else -> onSurfaceVariant
    }
    val tint = if (row.readable) baseTint else baseTint.copy(alpha = 0.45f)
    val titleColor = if (row.readable) onSurface else onSurface.copy(alpha = 0.45f)
    val subColor = if (row.readable) onSurfaceVariant else onSurfaceVariant.copy(alpha = 0.45f)

    Column(modifier = Modifier.fillMaxWidth().background(surfaceColor)) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .clickable(enabled = row.readable) { onRowClick(row) }
                .padding(horizontal = 14.dp, vertical = 9.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (multiSelect) {
                Checkbox(
                    checked = selected,
                    enabled = row.readable,
                    onCheckedChange = { onToggleSelect(row.name) },
                )
                Spacer(Modifier.width(4.dp))
            }
            Box(
                modifier = Modifier
                    .size(34.dp)
                    .background(tint.copy(alpha = 0.12f), RowIconShape),
                contentAlignment = Alignment.Center,
            ) {
                Icon(painter = iconPainter, contentDescription = null, tint = tint, modifier = Modifier.size(19.dp))
            }
            Spacer(Modifier.width(12.dp))
            Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Text(
                    text = row.name,
                    style = nameTextStyle,
                    fontWeight = if (row.isDir) FontWeight.Medium else FontWeight.Normal,
                    color = titleColor,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = row.metaText,
                    style = metaTextStyle,
                    color = subColor,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            if (row.isDir && row.readable) {
                Spacer(Modifier.width(6.dp))
                Icon(
                    painter = chevronPainter,
                    contentDescription = "进入文件夹",
                    tint = onSurfaceVariant,
                    modifier = Modifier.size(18.dp),
                )
            }
        }
        HorizontalDivider(
            modifier = Modifier.padding(start = 60.dp),
            thickness = 0.5.dp,
            color = dividerColor.copy(alpha = 0.65f),
        )
    }
}
