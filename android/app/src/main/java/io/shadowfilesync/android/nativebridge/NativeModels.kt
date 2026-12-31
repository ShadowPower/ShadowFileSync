package io.shadowfilesync.android.nativebridge

import androidx.compose.runtime.Immutable
import org.json.JSONArray
import org.json.JSONObject

data class ApiResult<T>(
    val ok: Boolean,
    val data: T?,
    val error: String?,
)

@Immutable
data class Snapshot(
    val deviceId: String = "",
    val shortId: String = "",
    val deviceName: String = "Android 设备",
    val lanIp: String = "",
    val listenPort: Int = 0,
    val isDiscovering: Boolean = false,
    val isServing: Boolean = false,
    val keepScreenOn: Boolean = false,
    val readOnly: Boolean = false,
    val autoAcceptTrusted: Boolean = true,
    val bufferMib: Int = 48,
    val restricted: Boolean = false,
    val restrictedRoots: List<String> = emptyList(),
    val serving: ServingStatus? = null,
    val pendingIncoming: IncomingPair? = null,
    val outgoingConnect: OutgoingConnect? = null,
    val activeSessions: List<ActiveSession> = emptyList(),
    val discoveredPeers: List<DiscoveredPeer> = emptyList(),
    val trustedPeers: List<TrustedPeer> = emptyList(),
    val activeJob: ActiveJob? = null,
    val previewStatus: PreviewStatus? = null,
    val lastError: String = "",
    val lastNotice: String = "",
)

@Immutable
data class PreviewStatus(
    val stage: String = "",
    val localScanned: Long = 0L,
    val remoteScanned: Long = 0L,
    val currentPath: String = "",
    val elapsedMs: Long = 0L,
)

@Immutable
data class ServingStatus(
    val controllerDeviceId: String,
    val controllerName: String,
    val controllerOs: String,
    val controllerForm: String,
    val controllerAddr: String,
    val currentActivity: String,
    val itemsProcessed: Long,
    val bytesSent: Long,
    val bytesRecv: Long,
    val sendBps: Long,
    val recvBps: Long,
    val activeLanes: Int,
)

@Immutable
data class IncomingPair(
    val peerDeviceId: String,
    val peerName: String,
    val peerOs: String,
    val peerForm: String,
    val remoteAddr: String,
    val sasDigits: String,
    val sasColors: List<Int>,
)

@Immutable
data class OutgoingConnect(
    val targetLabel: String,
    val peerName: String?,
    val peerOs: String?,
    val peerForm: String?,
    val sasDigits: String?,
    val sasColors: List<Int>?,
    val rePair: Boolean = false,
)

@Immutable
data class ActiveSession(
    val deviceId: String,
    val shortId: String,
    val deviceName: String,
    val os: String,
    val form: String,
    val remoteAddr: String,
    val remoteEndpoint: String = "",
    val rttMs: Double,
    val readOnly: Boolean,
    val restricted: Boolean,
    val reconnecting: Boolean,
    val bytesSent: Long,
    val bytesRecv: Long,
) {
    fun hasRecycleBin(): Boolean =
        !os.equals("Android", ignoreCase = true) && !os.equals("iOS", ignoreCase = true)
}

@Immutable
data class DiscoveredPeer(
    val deviceId: String,
    val shortId: String,
    val deviceName: String,
    val os: String,
    val form: String,
    val addr: String,
    val trusted: Boolean,
)

@Immutable
data class TrustedPeer(
    val deviceId: String,
    val shortId: String,
    val name: String,
    val os: String,
    val form: String,
    val lastAddr: String,
    val online: Boolean,
    val connected: Boolean,
)

@Immutable
data class TransferSummary(
    val filesTransferred: Long,
    val bytesTransferred: Long,
    val dirsCreated: Long,
    val itemsDeleted: Long,
    val skippedCount: Long = 0L,
    val warnings: List<String> = emptyList(),
)

@Immutable
data class ActiveJob(
    val jobId: Long,
    val kind: String,
    val running: Boolean,
    val completed: Boolean,
    val failed: Boolean,
    val error: String,
    val currentFile: String,
    val itemsDone: Long,
    val itemsTotal: Long,
    val bytesDone: Long,
    val bytesTotal: Long,
    val speedBps: Long,
    val avgSpeedBps: Long = 0L,
    val filesPerSec: Double = 0.0,
    val elapsedMs: Long = 0L,
    val summary: TransferSummary?,
)

@Immutable
data class QuickLocation(
    val label: String,
    val kind: String,
    val path: String,
)

@Immutable
data class VolumeEntry(
    val name: String,
    val path: String,
    val totalBytes: Long,
    val freeBytes: Long,
)

@Immutable
data class RootsInfo(
    val deviceName: String,
    val readOnly: Boolean,
    val restricted: Boolean,
    val defaultPath: String,
    val quick: List<QuickLocation>,
    val volumes: List<VolumeEntry>,
)

@Immutable
data class DirEntry(
    val name: String,
    val isDir: Boolean,
    val isSymlink: Boolean,
    val hidden: Boolean,
    val readable: Boolean,
    val size: Long,
    val modifiedSec: Long,
)

@Immutable
data class DirPage(
    val canonicalPath: String,
    val parentPath: String?,
    val entries: List<DirEntry>,
    val truncated: Boolean,
)

enum class SyncMode(
    val wire: String,
    val label: String,
    val desc: String,
    val localLabel: String,
    val localDesc: String,
) {
    TWO_WAY(
        wire = "two-way",
        label = "双向同步",
        desc = "两侧新文件自动互通，较新版本覆盖旧版本，不删除文件",
        localLabel = "双向同步",
        localDesc = "两个文件夹的新文件自动互通，较新版本覆盖旧版本，不删除文件",
    ),
    MIRROR_UPLOAD(
        wire = "mirror-upload",
        label = "镜像到对方",
        desc = "以手机文件夹为准同步到对方，并删除对方多余的文件",
        localLabel = "镜像到右侧",
        localDesc = "以左侧文件夹为准同步到右侧，并删除右侧多余的文件",
    ),
    UPDATE_UPLOAD(
        wire = "update-upload",
        label = "更新到对方",
        desc = "只上传手机新增和修改过的文件，不删除对方文件",
        localLabel = "更新到右侧",
        localDesc = "只复制左侧新增和修改过的文件到右侧，不删除右侧文件",
    ),
    MIRROR_DOWNLOAD(
        wire = "mirror-download",
        label = "镜像到手机",
        desc = "以对方文件夹为准同步到手机，并删除手机多余的文件",
        localLabel = "镜像到左侧",
        localDesc = "以右侧文件夹为准同步到左侧，并删除左侧多余的文件",
    ),
    UPDATE_DOWNLOAD(
        wire = "update-download",
        label = "更新到手机",
        desc = "只下载对方新增和修改过的文件，不删除手机文件",
        localLabel = "更新到左侧",
        localDesc = "只复制右侧新增和修改过的文件到左侧，不删除左侧文件",
    ),
}

enum class SyncCompareMode(val wire: String, val label: String, val desc: String) {
    TIME_SIZE("time-size", "时间与大小", "按修改时间和文件大小比对，速度最快"),
    SIZE("size", "仅看大小", "忽略修改时间，只比较文件大小，适合跨设备拷贝后的目录"),
    CONTENT("content", "比对内容", "大小相同时逐个校验文件内容，最准确但耗时稍长"),
}

enum class SyncDeletionMode(val wire: String, val label: String, val desc: String) {
    RECYCLE("recycle", "移到回收站", "远程端移入对方回收站；手机端无法移入文件管理的回收站，将直接删除"),
    PERMANENT("permanent", "永久删除", "直接删除多余或旧版文件，立即释放空间，无法恢复"),
    VERSIONS("versions", "保留历史版本", "删除或覆盖前自动备份到历史版本文件夹，防止误删"),
}

enum class SyncVersionStyle(val wire: String, val label: String, val desc: String) {
    FOLDER("folder", "按时间分目录", "每次同步按时间新建目录存放旧版文件，结构清晰"),
    FILE("file", "文件名加时间", "在原文件名后加上时间戳，同一文件的历史版本并排存放"),
    REPLACE("replace", "只保留最新一版", "每个文件只留最近一次的备份，自动覆盖更早版本"),
}

data class FilterGroupMeta(val index: Int, val label: String, val hint: String)

val SyncFilterGroups = listOf(
    FilterGroupMeta(0, "系统临时文件", ".DS_Store、._*、Thumbs.db、临时锁文件"),
    FilterGroupMeta(1, "应用缓存", ".cache、Cache、GPUCache、Code Cache"),
    FilterGroupMeta(2, "Web 与 Node.js", "node_modules、.next、.nuxt、.vite"),
    FilterGroupMeta(3, "Python 环境", "__pycache__、.venv、.pytest_cache"),
    FilterGroupMeta(4, "编译输出", "target、build、dist、.gradle、obj"),
    FilterGroupMeta(5, "版本控制", ".git、.svn、.hg、.bzr"),
    FilterGroupMeta(6, "编辑器配置", ".idea、.vscode"),
)

data class IgnoreFileMeta(val index: Int, val name: String, val hint: String)

// Exact order matching `sfs_protocol::types::IGNORE_FILES`!
val SyncIgnoreFiles = listOf(
    IgnoreFileMeta(0, ".gitignore", "Git 忽略规则（整目录忽略后不单独反选子文件）"),
    IgnoreFileMeta(1, ".ignore", "ripgrep 通用忽略规则，优先于 .gitignore"),
    IgnoreFileMeta(2, ".dockerignore", "Docker 忽略规则，支持 **/build 匹配各层目录"),
    IgnoreFileMeta(3, ".npmignore", "npm 忽略规则，不区分大小写，支持 *.{js,ts}"),
    IgnoreFileMeta(4, ".prettierignore", "Prettier 忽略规则，不区分大小写"),
    IgnoreFileMeta(5, ".rgignore", "ripgrep 规则，优先于 .ignore 与 .gitignore"),
    IgnoreFileMeta(6, ".eslintignore", "ESLint 忽略规则，不区分大小写"),
)

@Immutable
data class SyncFiltersConfig(
    val groups: List<Boolean> = List(7) { false },
    val ignores: List<Boolean> = List(7) { false },
    val cacheTag: Boolean = false,
    val exclude: String = "",
    val include: String = "",
    val minKb: Long = 0L,
    val maxKb: Long = 0L,
    val days: Int = 0,
) {
    fun activeRuleCount(): Int {
        var n = groups.count { it } + ignores.count { it }
        if (cacheTag) n++
        if (exclude.isNotBlank()) n++
        if (include.isNotBlank()) n++
        if (minKb > 0L) n++
        if (maxKb > 0L) n++
        if (days > 0) n++
        return n
    }

    fun toJson(): JSONObject = JSONObject().apply {
        put("groups", JSONArray().apply { groups.forEach { put(it) } })
        put("ignores", JSONArray().apply { ignores.forEach { put(it) } })
        put("cache_tag", cacheTag)
        put("exclude", exclude)
        put("include", include)
        put("min_kb", minKb.coerceAtLeast(0L))
        put("max_kb", maxKb.coerceAtLeast(0L))
        put("days", days.coerceAtLeast(0))
    }
}

@Immutable
data class SyncOptionsConfig(
    val mode: SyncMode = SyncMode.TWO_WAY,
    val compare: SyncCompareMode = SyncCompareMode.TIME_SIZE,
    val toleranceSec: Int = 0,
    val filters: SyncFiltersConfig = SyncFiltersConfig(),
    val deletion: SyncDeletionMode = SyncDeletionMode.PERMANENT,
    val versionStyle: SyncVersionStyle = SyncVersionStyle.FOLDER,
    val versionRetain: Int = 0,
    val verify: Boolean = false,
    val continueOnError: Boolean = true,
    val useHistory: Boolean = true,
) {
    fun shortSummary(): String {
        val parts = mutableListOf<String>()
        parts += compare.label
        parts += deletion.label
        val fc = filters.activeRuleCount()
        if (fc > 0) parts += "已设 $fc 项筛选"
        if (verify) parts += "写入校验"
        return parts.joinToString(" / ")
    }

    fun toJson(): JSONObject = JSONObject().apply {
        put("mode", mode.wire)
        put("compare", compare.wire)
        put("tolerance_sec", toleranceSec.coerceAtLeast(0))
        put("filters", filters.toJson())
        put("deletion", deletion.wire)
        put("version_style", versionStyle.wire)
        put("version_retain", versionRetain.coerceAtLeast(0))
        put("verify", verify)
        put("continue_on_error", continueOnError)
        put("use_history", useHistory)
    }
}

@Immutable
data class SavedSyncTask(
    val id: String = "",
    val name: String,
    val isLocal: Boolean,
    val peerDeviceId: String = "",
    val peerDeviceName: String = "",
    val leftDir: String,
    val rightDir: String,
    val options: SyncOptionsConfig = SyncOptionsConfig(),
    val lastSyncTs: Long = 0L,
) {
    fun toJson(): JSONObject = JSONObject().apply {
        put("id", id)
        put("name", name)
        put("is_local", isLocal)
        put("peer_device_id", peerDeviceId)
        put("peer_device_name", peerDeviceName)
        put("left_dir", leftDir)
        put("right_dir", rightDir)
        put("options", options.toJson())
        put("last_sync_ts", lastSyncTs)
    }
}

@Immutable
data class SyncActionItem(
    val relPath: String,
    val action: String,
    val isDir: Boolean,
    val size: Long,
    val localExists: Boolean = false,
    val remoteExists: Boolean = false,
    val localSize: Long = 0L,
    val remoteSize: Long = 0L,
    val conflictReason: String? = null,
)

@Immutable
data class SyncPreview(
    val previewId: Long,
    val localRoot: String,
    val remoteRoot: String,
    val modeWire: String,
    val uploadCount: Int,
    val downloadCount: Int,
    val deleteCount: Int,
    val localDeleteCount: Int = 0,
    val remoteWriteCount: Int = 0,
    val conflictCount: Int = 0,
    val manualSkippedCount: Int = 0,
    val actionableCount: Int = 0,
    val equalCount: Int = 0,
    val totalBytes: Long,
    val totalItems: Int,
    val truncated: Boolean,
    val skippedCount: Int = 0,
    val warnings: List<String> = emptyList(),
    val items: List<SyncActionItem>,
) {
    fun hasRemoteWrite(): Boolean =
        remoteWriteCount > 0 || uploadCount > 0 || deleteCount > localDeleteCount
}

data class PreviewPage(
    val totalMatched: Int,
    val offset: Int,
    val hasMore: Boolean,
    val items: List<SyncActionItem>,
)

object NativeParser {
    private fun JSONObject.optStringOrNull(key: String): String? =
        if (has(key) && !isNull(key)) optString(key) else null

    private fun JSONArray?.toStringList(): List<String> {
        if (this == null) return emptyList()
        return List(length()) { i -> optString(i) }
    }

    private fun JSONArray?.toIntList(): List<Int> {
        if (this == null) return emptyList()
        return List(length()) { i -> optInt(i) }
    }

    fun parseUnit(json: String): ApiResult<Unit> = runCatching {
        val root = JSONObject(json)
        val ok = root.optBoolean("ok", false)
        ApiResult(ok, if (ok) Unit else null, root.optStringOrNull("error"))
    }.getOrElse { ApiResult(false, null, it.message ?: "解析失败") }

    fun parseLong(json: String): ApiResult<Long> = runCatching {
        val root = JSONObject(json)
        val ok = root.optBoolean("ok", false)
        ApiResult(ok, if (ok) root.optLong("data") else null, root.optStringOrNull("error"))
    }.getOrElse { ApiResult(false, null, it.message ?: "解析失败") }

    fun parseSnapshot(json: String): ApiResult<Snapshot> = runCatching {
        val root = JSONObject(json)
        if (!root.optBoolean("ok", false)) {
            return ApiResult(false, null, root.optStringOrNull("error"))
        }
        val d = root.getJSONObject("data")
        val servingObj = d.optJSONObject("serving")
        val serving = servingObj?.let { s ->
            ServingStatus(
                controllerDeviceId = s.optString("controllerDeviceId"),
                controllerName = s.optString("controllerName"),
                controllerOs = s.optString("controllerOs"),
                controllerForm = s.optString("controllerForm"),
                controllerAddr = s.optString("controllerAddr"),
                currentActivity = s.optString("currentActivity"),
                itemsProcessed = s.optLong("itemsProcessed"),
                bytesSent = s.optLong("bytesSent"),
                bytesRecv = s.optLong("bytesRecv"),
                sendBps = s.optLong("sendBps"),
                recvBps = s.optLong("recvBps"),
                activeLanes = s.optInt("activeLanes"),
            )
        }
        val incoming = d.optJSONObject("pendingIncoming")?.let { p ->
            IncomingPair(
                peerDeviceId = p.optString("peerDeviceId"),
                peerName = p.optString("peerName"),
                peerOs = p.optString("peerOs"),
                peerForm = p.optString("peerForm"),
                remoteAddr = p.optString("remoteAddr"),
                sasDigits = p.optString("sasDigits"),
                sasColors = p.optJSONArray("sasColors").toIntList(),
            )
        }
        val outgoing = d.optJSONObject("outgoingConnect")?.let { o ->
            OutgoingConnect(
                targetLabel = o.optString("targetLabel"),
                peerName = o.optStringOrNull("peerName"),
                peerOs = o.optStringOrNull("peerOs"),
                peerForm = o.optStringOrNull("peerForm"),
                sasDigits = o.optStringOrNull("sasDigits"),
                sasColors = if (o.has("sasColors") && !o.isNull("sasColors")) {
                    o.optJSONArray("sasColors").toIntList()
                } else null,
                rePair = o.optBoolean("rePair", false),
            )
        }
        val sessionsArr = d.optJSONArray("activeSessions") ?: JSONArray()
        val activeSessions = List(sessionsArr.length()) { i ->
            val s = sessionsArr.getJSONObject(i)
            ActiveSession(
                deviceId = s.optString("deviceId"),
                shortId = s.optString("shortId"),
                deviceName = s.optString("deviceName"),
                os = s.optString("os"),
                form = s.optString("form"),
                remoteAddr = s.optString("remoteAddr"),
                remoteEndpoint = s.optString("remoteEndpoint"),
                rttMs = s.optDouble("rttMs", 0.5),
                readOnly = s.optBoolean("readOnly"),
                restricted = s.optBoolean("restricted"),
                reconnecting = s.optBoolean("reconnecting"),
                bytesSent = s.optLong("bytesSent"),
                bytesRecv = s.optLong("bytesRecv"),
            )
        }
        val discArr = d.optJSONArray("discoveredPeers") ?: JSONArray()
        val discoveredPeers = List(discArr.length()) { i ->
            val p = discArr.getJSONObject(i)
            DiscoveredPeer(
                deviceId = p.optString("deviceId"),
                shortId = p.optString("shortId"),
                deviceName = p.optString("deviceName"),
                os = p.optString("os"),
                form = p.optString("form"),
                addr = p.optString("addr"),
                trusted = p.optBoolean("trusted"),
            )
        }
        val trustArr = d.optJSONArray("trustedPeers") ?: JSONArray()
        val trustedPeers = List(trustArr.length()) { i ->
            val t = trustArr.getJSONObject(i)
            TrustedPeer(
                deviceId = t.optString("deviceId"),
                shortId = t.optString("shortId"),
                name = t.optString("name"),
                os = t.optString("os"),
                form = t.optString("form"),
                lastAddr = t.optString("lastAddr"),
                online = t.optBoolean("online"),
                connected = t.optBoolean("connected"),
            )
        }
        val activeJob = d.optJSONObject("activeJob")?.let { j ->
            val sumObj = j.optJSONObject("summary")
            val summary = sumObj?.let { s ->
                TransferSummary(
                    filesTransferred = s.optLong("files_transferred"),
                    bytesTransferred = s.optLong("bytes_transferred"),
                    dirsCreated = s.optLong("dirs_created"),
                    itemsDeleted = s.optLong("items_deleted"),
                    skippedCount = s.optLong("skipped_count"),
                    warnings = s.optJSONArray("warnings").toStringList(),
                )
            }
            ActiveJob(
                jobId = j.optLong("jobId"),
                kind = j.optString("kind"),
                running = j.optBoolean("running"),
                completed = j.optBoolean("completed"),
                failed = j.optBoolean("failed"),
                error = j.optString("error"),
                currentFile = j.optString("currentFile"),
                itemsDone = j.optLong("itemsDone"),
                itemsTotal = j.optLong("itemsTotal"),
                bytesDone = j.optLong("bytesDone"),
                bytesTotal = j.optLong("bytesTotal"),
                speedBps = j.optLong("speedBps"),
                avgSpeedBps = j.optLong("avgSpeedBps", 0L),
                filesPerSec = j.optDouble("filesPerSec", 0.0),
                elapsedMs = j.optLong("elapsedMs", 0L),
                summary = summary,
            )
        }
        val previewStatus = d.optJSONObject("previewStatus")?.let { p ->
            PreviewStatus(
                stage = p.optString("stage"),
                localScanned = p.optLong("localScanned"),
                remoteScanned = p.optLong("remoteScanned"),
                currentPath = p.optString("currentPath"),
                elapsedMs = p.optLong("elapsedMs"),
            )
        }
        ApiResult(
            ok = true,
            data = Snapshot(
                deviceId = d.optString("deviceId"),
                shortId = d.optString("shortId"),
                deviceName = d.optString("deviceName"),
                lanIp = d.optString("lanIp"),
                listenPort = d.optInt("listenPort"),
                isDiscovering = d.optBoolean("isDiscovering"),
                isServing = d.optBoolean("isServing"),
                keepScreenOn = d.optBoolean("keepScreenOn"),
                readOnly = d.optBoolean("readOnly"),
                autoAcceptTrusted = d.optBoolean("autoAcceptTrusted"),
                bufferMib = d.optInt("bufferMib", 48),
                restricted = d.optBoolean("restricted"),
                restrictedRoots = d.optJSONArray("restrictedRoots").toStringList(),
                serving = serving,
                pendingIncoming = incoming,
                outgoingConnect = outgoing,
                activeSessions = activeSessions,
                discoveredPeers = discoveredPeers,
                trustedPeers = trustedPeers,
                activeJob = activeJob,
                previewStatus = previewStatus,
                lastError = d.optString("lastError"),
                lastNotice = d.optString("lastNotice"),
            ),
            error = null,
        )
    }.getOrElse { ApiResult(false, null, it.message ?: "状态解析失败") }

    fun parseRoots(json: String): ApiResult<RootsInfo> = runCatching {
        val root = JSONObject(json)
        if (!root.optBoolean("ok", false)) {
            return ApiResult(false, null, root.optStringOrNull("error"))
        }
        val d = root.getJSONObject("data")
        val quickArr = d.optJSONArray("quick") ?: JSONArray()
        val quick = List(quickArr.length()) { i ->
            val q = quickArr.getJSONObject(i)
            QuickLocation(
                label = q.optString("label"),
                kind = q.optString("kind"),
                path = q.optString("path"),
            )
        }
        val volArr = d.optJSONArray("volumes") ?: JSONArray()
        val volumes = List(volArr.length()) { i ->
            val v = volArr.getJSONObject(i)
            VolumeEntry(
                name = v.optString("name"),
                path = v.optString("path"),
                totalBytes = v.optLong("total_bytes"),
                freeBytes = v.optLong("free_bytes"),
            )
        }
        ApiResult(
            ok = true,
            data = RootsInfo(
                deviceName = d.optString("device_name"),
                readOnly = d.optBoolean("read_only"),
                restricted = d.optBoolean("restricted"),
                defaultPath = d.optString("default_path"),
                quick = quick,
                volumes = volumes,
            ),
            error = null,
        )
    }.getOrElse { ApiResult(false, null, it.message ?: "目录根解析失败") }

    fun parseDirPage(json: String): ApiResult<DirPage> = runCatching {
        val root = JSONObject(json)
        if (!root.optBoolean("ok", false)) {
            return ApiResult(false, null, root.optStringOrNull("error"))
        }
        val d = root.getJSONObject("data")
        val entriesArr = d.optJSONArray("entries") ?: JSONArray()
        val entries = List(entriesArr.length()) { i ->
            val e = entriesArr.getJSONObject(i)
            DirEntry(
                name = e.optString("name"),
                isDir = e.optBoolean("is_dir"),
                isSymlink = e.optBoolean("is_symlink"),
                hidden = e.optBoolean("hidden"),
                readable = e.optBoolean("readable", true),
                size = e.optLong("size"),
                modifiedSec = e.optLong("modified_sec"),
            )
        }
        ApiResult(
            ok = true,
            data = DirPage(
                canonicalPath = d.optString("canonical_path"),
                parentPath = d.optStringOrNull("parent_path"),
                entries = entries,
                truncated = d.optBoolean("truncated"),
            ),
            error = null,
        )
    }.getOrElse { ApiResult(false, null, it.message ?: "目录列表解析失败") }

    fun parseSyncPreview(json: String): ApiResult<SyncPreview> = runCatching {
        val root = JSONObject(json)
        if (!root.optBoolean("ok", false)) {
            return ApiResult(false, null, root.optStringOrNull("error"))
        }
        val d = root.getJSONObject("data")
        val itemsArr = d.optJSONArray("items") ?: JSONArray()
        val items = List(itemsArr.length()) { i ->
            val it = itemsArr.getJSONObject(i)
            SyncActionItem(
                relPath = it.optString("rel_path"),
                action = it.optString("action"),
                isDir = it.optBoolean("is_dir"),
                size = it.optLong("size"),
                localExists = it.optBoolean("local_exists", false),
                remoteExists = it.optBoolean("remote_exists", false),
                localSize = it.optLong("local_size", 0L),
                remoteSize = it.optLong("remote_size", 0L),
                conflictReason = it.optStringOrNull("conflict_reason"),
            )
        }
        ApiResult(
            ok = true,
            data = SyncPreview(
                previewId = d.optLong("preview_id"),
                localRoot = d.optString("local_root"),
                remoteRoot = d.optString("remote_root"),
                modeWire = d.optString("mode"),
                uploadCount = d.optInt("upload_count"),
                downloadCount = d.optInt("download_count"),
                deleteCount = d.optInt("delete_count"),
                localDeleteCount = d.optInt("local_delete_count", 0),
                remoteWriteCount = d.optInt("remote_write_count", 0),
                conflictCount = d.optInt("conflict_count", 0),
                manualSkippedCount = d.optInt("manual_skipped_count", 0),
                actionableCount = d.optInt("actionable_count", items.size),
                equalCount = d.optInt("equal_count", 0),
                totalBytes = d.optLong("total_bytes"),
                totalItems = d.optInt("total_items", items.size),
                truncated = d.optBoolean("truncated", false),
                skippedCount = d.optInt("skipped_count", 0),
                warnings = d.optJSONArray("warnings").toStringList(),
                items = items,
            ),
            error = null,
        )
    }.getOrElse { ApiResult(false, null, it.message ?: "同步预览解析失败") }

    fun parsePreviewPage(json: String): ApiResult<PreviewPage> = runCatching {
        val root = JSONObject(json)
        if (!root.optBoolean("ok", false)) {
            return ApiResult(false, null, root.optStringOrNull("error"))
        }
        val d = root.getJSONObject("data")
        val itemsArr = d.optJSONArray("items") ?: JSONArray()
        val items = List(itemsArr.length()) { i ->
            val it = itemsArr.getJSONObject(i)
            SyncActionItem(
                relPath = it.optString("rel_path"),
                action = it.optString("action"),
                isDir = it.optBoolean("is_dir"),
                size = it.optLong("size"),
                localExists = it.optBoolean("local_exists", false),
                remoteExists = it.optBoolean("remote_exists", false),
                localSize = it.optLong("local_size", 0L),
                remoteSize = it.optLong("remote_size", 0L),
                conflictReason = it.optStringOrNull("conflict_reason"),
            )
        }
        ApiResult(
            ok = true,
            data = PreviewPage(
                totalMatched = d.optInt("total_matched", items.size),
                offset = d.optInt("offset", 0),
                hasMore = d.optBoolean("has_more", false),
                items = items,
            ),
            error = null,
        )
    }.getOrElse { ApiResult(false, null, it.message ?: "加载文件列表失败") }

    private fun parseSyncOptionsObj(o: JSONObject?): SyncOptionsConfig {
        if (o == null) return SyncOptionsConfig()
        val modeWire = o.optString("mode", SyncMode.TWO_WAY.wire)
        val mode = SyncMode.entries.find { it.wire == modeWire } ?: SyncMode.TWO_WAY
        val cmpWire = o.optString("compare", SyncCompareMode.TIME_SIZE.wire)
        val compare = SyncCompareMode.entries.find { it.wire == cmpWire } ?: SyncCompareMode.TIME_SIZE
        val delWire = o.optString("deletion", SyncDeletionMode.PERMANENT.wire)
        val deletion = SyncDeletionMode.entries.find { it.wire == delWire } ?: SyncDeletionMode.PERMANENT
        val styWire = o.optString("version_style", SyncVersionStyle.FOLDER.wire)
        val style = SyncVersionStyle.entries.find { it.wire == styWire } ?: SyncVersionStyle.FOLDER
        val f = o.optJSONObject("filters")
        val groupsArr = f?.optJSONArray("groups")
        val groups = List(7) { idx -> groupsArr?.optBoolean(idx, false) ?: false }
        val ignoresArr = f?.optJSONArray("ignores")
        val ignores = List(7) { idx -> ignoresArr?.optBoolean(idx, false) ?: false }
        val filters = SyncFiltersConfig(
            groups = groups,
            ignores = ignores,
            cacheTag = f?.optBoolean("cache_tag", false) ?: false,
            exclude = f?.optString("exclude").orEmpty(),
            include = f?.optString("include").orEmpty(),
            minKb = f?.optLong("min_kb", 0L) ?: 0L,
            maxKb = f?.optLong("max_kb", 0L) ?: 0L,
            days = f?.optInt("days", 0) ?: 0,
        )
        return SyncOptionsConfig(
            mode = mode,
            compare = compare,
            toleranceSec = o.optInt("tolerance_sec", 0),
            filters = filters,
            deletion = deletion,
            versionStyle = style,
            versionRetain = o.optInt("version_retain", 0),
            verify = o.optBoolean("verify", false),
            continueOnError = o.optBoolean("continue_on_error", true),
            useHistory = o.optBoolean("use_history", true),
        )
    }

    private fun parseTaskObj(t: JSONObject): SavedSyncTask = SavedSyncTask(
        id = t.optString("id"),
        name = t.optString("name"),
        isLocal = t.optBoolean("is_local", true),
        peerDeviceId = t.optString("peer_device_id"),
        peerDeviceName = t.optString("peer_device_name"),
        leftDir = t.optString("left_dir"),
        rightDir = t.optString("right_dir"),
        options = parseSyncOptionsObj(t.optJSONObject("options")),
        lastSyncTs = t.optLong("last_sync_ts", 0L),
    )

    fun parseSyncTasks(json: String): ApiResult<List<SavedSyncTask>> = runCatching {
        val root = JSONObject(json)
        if (!root.optBoolean("ok", false)) {
            return ApiResult(false, null, root.optStringOrNull("error"))
        }
        val arr = root.optJSONArray("data") ?: JSONArray()
        val list = List(arr.length()) { i -> parseTaskObj(arr.getJSONObject(i)) }
        ApiResult(true, list, null)
    }.getOrElse { ApiResult(false, null, it.message ?: "读取同步任务失败") }

    fun parseSavedSyncTask(json: String): ApiResult<SavedSyncTask> = runCatching {
        val root = JSONObject(json)
        if (!root.optBoolean("ok", false)) {
            return ApiResult(false, null, root.optStringOrNull("error"))
        }
        val d = root.getJSONObject("data")
        ApiResult(true, parseTaskObj(d), null)
    }.getOrElse { ApiResult(false, null, it.message ?: "保存同步任务失败") }
}
