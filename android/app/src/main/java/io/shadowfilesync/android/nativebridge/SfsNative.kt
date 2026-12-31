package io.shadowfilesync.android.nativebridge

import android.content.Context
import android.media.MediaScannerConnection
import android.util.Log
import org.json.JSONArray
import java.lang.ref.WeakReference

object SfsNative {
    private const val TAG = "SfsNative"

    @Volatile
    private var appContextRef: WeakReference<Context>? = null

    init {
        System.loadLibrary("sfs_android")
    }

    fun attachContext(context: Context) {
        appContextRef = WeakReference(context.applicationContext)
    }

    /**
     * Invoked from Rust background media-scan batch thread whenever files are published
     * to local Android storage so Gallery / Files reflect new items immediately.
     */
    @JvmStatic
    fun onFilesPublished(pathsJson: String) {
        val ctx = appContextRef?.get() ?: return
        try {
            val arr = JSONArray(pathsJson)
            if (arr.length() == 0) return
            val paths = Array(arr.length()) { i -> arr.getString(i) }
            MediaScannerConnection.scanFile(ctx, paths, null, null)
        } catch (t: Throwable) {
            Log.w(TAG, "Media scan notification failed", t)
        }
    }

    @JvmStatic external fun nativeInit(dataDir: String, deviceName: String): String
    @JvmStatic external fun nativeSetNetworkInterfaces(ifacesJson: String)
    @JvmStatic external fun nativeEnterPeerView()
    @JvmStatic external fun nativeLeavePeerView()
    @JvmStatic external fun nativeShutdownIfIdle()
    @JvmStatic external fun nativePollSnapshot(): String

    @JvmStatic external fun nativeSetDeviceName(name: String)
    @JvmStatic external fun nativeSetReadOnly(readOnly: Boolean)
    @JvmStatic external fun nativeSetAutoAcceptTrusted(autoAccept: Boolean)
    @JvmStatic external fun nativeSetBufferMib(mib: Int)
    @JvmStatic external fun nativeSetAccessScope(restricted: Boolean, rootsJson: String)
    @JvmStatic external fun nativeForgetTrusted(deviceId: String)

    @JvmStatic external fun nativeConnectDiscovered(deviceId: String): String
    @JvmStatic external fun nativeConnectTrusted(deviceId: String): String
    @JvmStatic external fun nativeConnectManual(addr: String): String
    @JvmStatic external fun nativeCancelOutgoing()
    @JvmStatic external fun nativeAnswerIncoming(accepted: Boolean, rememberTrust: Boolean, readOnly: Boolean)
    @JvmStatic external fun nativeDisconnectServing()
    @JvmStatic external fun nativeDisconnectController(deviceId: String)
    @JvmStatic external fun nativeClearError()
    @JvmStatic external fun nativeInjectNsdPeer(
        deviceId: String,
        name: String,
        osStr: String,
        formStr: String,
        ipStr: String,
        port: Int,
    )

    @JvmStatic external fun nativeGetRemoteRoots(deviceId: String): String
    @JvmStatic external fun nativeListRemoteDir(
        deviceId: String,
        path: String,
        includeFiles: Boolean,
        includeHidden: Boolean,
        bypassCache: Boolean,
    ): String
    @JvmStatic external fun nativeRemoteMkdir(deviceId: String, parentPath: String, name: String): String

    @JvmStatic external fun nativeGetLocalRoots(): String
    @JvmStatic external fun nativeListLocalDir(
        path: String,
        includeFiles: Boolean,
        includeHidden: Boolean,
    ): String
    @JvmStatic external fun nativeLocalMkdir(parentPath: String, name: String): String

    @JvmStatic external fun nativeStartSendPaths(
        deviceId: String,
        localPathsJson: String,
        remoteDir: String,
        overwrite: Boolean,
    ): String
    @JvmStatic external fun nativeStartReceivePaths(
        deviceId: String,
        remoteRoot: String,
        remoteRelsJson: String,
        localDir: String,
    ): String
    @JvmStatic external fun nativePreviewDirSync(
        deviceId: String,
        localDir: String,
        remoteDir: String,
        modeStr: String,
    ): String
    @JvmStatic external fun nativeStartExecuteDirSync(deviceId: String, previewId: Long): String
    @JvmStatic external fun nativePreviewLocalDirSync(
        leftDir: String,
        rightDir: String,
        modeStr: String,
    ): String
    @JvmStatic external fun nativeStartExecuteLocalDirSync(previewId: Long): String
    @JvmStatic external fun nativeListSyncTasks(): String
    @JvmStatic external fun nativeSaveSyncTask(taskJson: String): String
    @JvmStatic external fun nativeDeleteSyncTask(taskId: String): String
    @JvmStatic external fun nativePreviewSyncWithOptions(
        deviceId: String,
        leftDir: String,
        rightDir: String,
        optionsJson: String,
    ): String
    @JvmStatic external fun nativeQueryPreviewPage(
        previewId: Long,
        filter: String,
        query: String,
        offset: Int,
        limit: Int,
    ): String
    @JvmStatic external fun nativeUpdatePreviewOverrides(
        previewId: Long,
        overridesJson: String,
    ): String
    @JvmStatic external fun nativeStartExecuteSync(previewId: Long, taskId: String): String
    @JvmStatic external fun nativeCancelActiveJob()
    @JvmStatic external fun nativeCancelPreview()
    @JvmStatic external fun nativeClearCachedPreview()
    @JvmStatic external fun nativeClearFinishedJob()
    @JvmStatic external fun nativeGetActiveJobId(): Long
}
