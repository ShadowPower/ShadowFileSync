package io.shadowfilesync.android.system

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import io.shadowfilesync.android.nativebridge.SfsNative
import org.json.JSONArray
import java.net.Inet4Address
import java.net.NetworkInterface
import java.util.ArrayDeque
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * Bridges Android's restricted networking APIs to Rust `sfs-peer`:
 * 1. Computes active LAN IPv4 + broadcast addresses via `ConnectivityManager` (works on Android 11+
 *    where POSIX `getifaddrs` is restricted by SELinux) and pushes them to `SfsNative`.
 * 2. Holds `WifiManager.MulticastLock` ONLY while active in foreground/discovering.
 * 3. Runs a serialized Android `NsdManager` listener for `_shadowfilesync._tcp.` (v2-checked)
 *    so concurrent peers never drop with `FAILURE_ALREADY_ACTIVE`.
 */
class NetworkHelper(context: Context) {
    private val appContext = context.applicationContext
    private val cm = appContext.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
    private val wifiManager = appContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
    private val nsdManager = appContext.getSystemService(Context.NSD_SERVICE) as? NsdManager

    private var multicastLock: WifiManager.MulticastLock? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var nsdDiscoveryListener: NsdManager.DiscoveryListener? = null

    private data class NsdResolvedPeer(
        val id: String,
        val name: String,
        val os: String,
        val form: String,
        val host: String,
        val port: Int,
    )

    private val mainHandler = Handler(Looper.getMainLooper())
    private val resolveWatchdog = Executors.newSingleThreadScheduledExecutor()
    private val netLock = Any()
    private val activeNetworks = LinkedHashSet<Network>()
    private val resolveLock = Any()
    private val resolveQueue = ArrayDeque<Pair<NsdServiceInfo, Int>>()
    // Live NSD peers kept refreshed every 4s because NsdManager.onServiceFound is edge-triggered
    // while Rust DiscoveryHandle evicts unseen peers after PEER_TTL (8s).
    private val resolvedPeers = LinkedHashMap<String, NsdResolvedPeer>()
    private var nsdRefreshTask: ScheduledFuture<*>? = null
    // Tracks actual OS-level `nsd.resolveService` completion independently of `resolveEpoch`
    // so stop()->start() never dispatches an overlapping resolve (FAILURE_ALREADY_ACTIVE).
    private var osResolving = false
    private var resolveEpoch = 0L

    @Volatile
    private var disposed = false
    @Volatile
    private var started = false
    @Volatile
    private var nsdActive = false

    fun start() {
        synchronized(netLock) {
            if (disposed || started) return
            started = true
            synchronized(resolveLock) {
                resolveEpoch++
                resolveQueue.clear()
                resolvedPeers.clear()
            }
            refreshInterfaces()
            acquireMulticastLock()
            registerNetworkCallback()
            startNsdDiscoveryLocked()
            startNsdRefreshLocked()
        }
    }

    fun stop() {
        synchronized(netLock) {
            if (!started) return
            started = false
            mainHandler.removeCallbacksAndMessages(null)
            activeNetworks.clear()
            stopNsdRefreshLocked()
            stopNsdDiscoveryLocked()
            synchronized(resolveLock) {
                resolveEpoch++
                resolveQueue.clear()
                resolvedPeers.clear()
            }
            unregisterNetworkCallback()
            releaseMulticastLock()
        }
    }

    fun dispose() {
        synchronized(netLock) {
            disposed = true
            started = false
            mainHandler.removeCallbacksAndMessages(null)
            activeNetworks.clear()
            stopNsdRefreshLocked()
            stopNsdDiscoveryLocked()
            synchronized(resolveLock) {
                resolveEpoch++
                resolveQueue.clear()
                resolvedPeers.clear()
            }
            unregisterNetworkCallback()
            releaseMulticastLock()
        }
        resolveWatchdog.shutdownNow()
    }

    fun refreshInterfaces() {
        val pairs = linkedSetOf<Pair<String, String>>()

        // Primary: ConnectivityManager LinkProperties (reliable on Android 11–16)
        runCatching {
            @Suppress("DEPRECATION")
            val networks = cm.allNetworks
            for (net in networks) {
                val caps = cm.getNetworkCapabilities(net) ?: continue
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) continue
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) &&
                    !caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) &&
                    !caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
                ) {
                    continue
                }
                val lp = cm.getLinkProperties(net) ?: continue
                collectFromLinkProperties(lp, pairs)
            }
        }

        // Secondary fallback: NetworkInterface enumeration (catches local Wi-Fi Hotspot AP interface,
        // while excluding VPN / cellular / dummy interfaces so WAN beacons never leak).
        runCatching {
            val ifaces = NetworkInterface.getNetworkInterfaces() ?: return@runCatching
            while (ifaces.hasMoreElements()) {
                val nif = ifaces.nextElement()
                if (!nif.isUp || nif.isLoopback) continue
                val n = nif.name.lowercase()
                if (n.startsWith("tun") || n.startsWith("tap") || n.startsWith("ppp") ||
                    n.startsWith("v4-") || n.contains("rmnet") || n.contains("ccmni") ||
                    n.startsWith("pdp") || n.startsWith("clat") || n.startsWith("seth_lte") ||
                    n.startsWith("epdg") || n.startsWith("iwlan") || n.startsWith("wwan") ||
                    n.startsWith("wg") || n.startsWith("dummy") || n.startsWith("lo")
                ) {
                    continue
                }
                for (ia in nif.interfaceAddresses) {
                    val addr = ia.address as? Inet4Address ?: continue
                    if (addr.isLoopbackAddress || addr.isLinkLocalAddress) continue
                    val ip = addr.hostAddress ?: continue
                    val prefix = ia.networkPrefixLength.toInt()
                    val bcast = ia.broadcast?.hostAddress
                        ?: if (prefix in 1..32) computeBroadcast(addr, prefix) else continue
                    pairs.add(ip to bcast)
                }
            }
        }

        val json = JSONArray()
        for ((ip, bcast) in pairs) {
            val pair = JSONArray()
            pair.put(ip)
            pair.put(bcast)
            json.put(pair)
        }
        runCatching { SfsNative.nativeSetNetworkInterfaces(json.toString()) }
    }

    private fun collectFromLinkProperties(
        lp: LinkProperties,
        out: MutableSet<Pair<String, String>>,
    ) {
        for (la in lp.linkAddresses) {
            val addr = la.address as? Inet4Address ?: continue
            if (addr.isLoopbackAddress || addr.isLinkLocalAddress) continue
            val ip = addr.hostAddress ?: continue
            val bcast = computeBroadcast(addr, la.prefixLength)
            out.add(ip to bcast)
        }
    }

    private fun computeBroadcast(addr: Inet4Address, prefixLen: Int): String {
        val raw = addr.address
        val ipInt = ((raw[0].toInt() and 0xFF) shl 24) or
            ((raw[1].toInt() and 0xFF) shl 16) or
            ((raw[2].toInt() and 0xFF) shl 8) or
            (raw[3].toInt() and 0xFF)
        val clamped = prefixLen.coerceIn(0, 32)
        val mask = if (clamped == 0) 0 else (-1 shl (32 - clamped))
        val bcast = ipInt or mask.inv()
        return "${(bcast ushr 24) and 0xFF}.${(bcast ushr 16) and 0xFF}.${(bcast ushr 8) and 0xFF}.${bcast and 0xFF}"
    }

    private fun acquireMulticastLock() {
        runCatching {
            val lock = wifiManager?.createMulticastLock("ShadowFileSync-mDNS")
            lock?.setReferenceCounted(false)
            lock?.acquire()
            multicastLock = lock
        }.onFailure { Log.w(TAG, "Unable to acquire MulticastLock", it) }
    }

    private fun releaseMulticastLock() {
        runCatching {
            if (multicastLock?.isHeld == true) {
                multicastLock?.release()
            }
        }
        multicastLock = null
    }

    private fun registerNetworkCallback() {
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val needRestart = synchronized(netLock) {
                    if (disposed || !started) return
                    val hadOther = activeNetworks.isNotEmpty() && !activeNetworks.contains(network)
                    activeNetworks.add(network)
                    hadOther || !nsdActive
                }
                refreshInterfaces()
                if (needRestart) {
                    restartNsdDiscovery()
                }
            }

            override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
                if (!disposed && started) refreshInterfaces()
            }

            override fun onLost(network: Network) {
                val needRestart = synchronized(netLock) {
                    if (disposed || !started) return
                    activeNetworks.remove(network)
                    if (activeNetworks.isEmpty()) {
                        // Stop NSD while offline instead of restarting into a disconnected link;
                        // `onAvailable` will restart it cleanly once Wi-Fi/Ethernet returns.
                        stopNsdDiscoveryLocked()
                        synchronized(resolveLock) {
                            resolveEpoch++
                            resolveQueue.clear()
                            resolvedPeers.clear()
                        }
                        false
                    } else {
                        // Another LAN interface (e.g. Wi-Fi alongside unplugged USB Ethernet)
                        // is still connected: refresh NSD on the remaining interface!
                        true
                    }
                }
                refreshInterfaces()
                if (needRestart) {
                    restartNsdDiscovery()
                }
            }
        }
        val req = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .build()
        runCatching {
            cm.registerNetworkCallback(req, cb)
            networkCallback = cb
        }.onFailure { Log.w(TAG, "NetworkCallback registration failed", it) }
    }

    private fun unregisterNetworkCallback() {
        networkCallback?.let { cb ->
            runCatching { cm.unregisterNetworkCallback(cb) }
        }
        networkCallback = null
    }

    private fun startNsdDiscoveryLocked() {
        val nsd = nsdManager ?: return
        val listener = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(regType: String) {
                synchronized(netLock) {
                    if (nsdDiscoveryListener === this) {
                        nsdActive = true
                    }
                }
            }

            override fun onServiceFound(serviceInfo: NsdServiceInfo) {
                if (!started) return
                enqueueResolve(serviceInfo)
            }

            override fun onServiceLost(serviceInfo: NsdServiceInfo) {
                synchronized(resolveLock) {
                    resolvedPeers.remove(serviceInfo.serviceName)
                }
            }
            override fun onDiscoveryStopped(serviceType: String) {
                synchronized(netLock) {
                    if (nsdDiscoveryListener === this) {
                        nsdActive = false
                        nsdDiscoveryListener = null
                    }
                }
            }

            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                synchronized(netLock) {
                    if (nsdDiscoveryListener === this) {
                        nsdActive = false
                        nsdDiscoveryListener = null
                    }
                }
                runCatching { nsd.stopServiceDiscovery(this) }
            }

            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {}
        }
        // Assign listener & active flag BEFORE `discoverServices` so an immediate async
        // `onStartDiscoveryFailed` callback is never overwritten by a stale post-call assignment.
        nsdDiscoveryListener = listener
        nsdActive = true
        runCatching {
            nsd.discoverServices("_shadowfilesync._tcp.", NsdManager.PROTOCOL_DNS_SD, listener)
        }.onFailure {
            if (nsdDiscoveryListener === listener) {
                nsdDiscoveryListener = null
                nsdActive = false
            }
            Log.w(TAG, "NSD start failed", it)
        }
    }

    fun restartDiscovery() {
        restartNsdDiscovery()
    }

    private fun restartNsdDiscovery() {
        synchronized(netLock) {
            if (disposed || !started) return
            stopNsdDiscoveryLocked()
            synchronized(resolveLock) {
                resolveEpoch++
                resolveQueue.clear()
                resolvedPeers.clear()
            }
            startNsdDiscoveryLocked()
        }
    }

    private fun startNsdRefreshLocked() {
        if (nsdRefreshTask != null) return
        runCatching {
            nsdRefreshTask = resolveWatchdog.scheduleWithFixedDelay({
                if (disposed || !started || !nsdActive) return@scheduleWithFixedDelay
                val peers = synchronized(resolveLock) {
                    if (disposed || !started) emptyList() else resolvedPeers.values.toList()
                }
                for (p in peers) {
                    runCatching {
                        SfsNative.nativeInjectNsdPeer(p.id, p.name, p.os, p.form, p.host, p.port)
                    }
                }
            }, NSD_KEEPALIVE_MS, NSD_KEEPALIVE_MS, TimeUnit.MILLISECONDS)
        }
    }

    private fun stopNsdRefreshLocked() {
        nsdRefreshTask?.cancel(false)
        nsdRefreshTask = null
    }

    private fun enqueueResolve(info: NsdServiceInfo, attempt: Int = 0) {
        synchronized(resolveLock) {
            if (disposed || !started) return
            if (resolveQueue.size < 32) {
                resolveQueue.addLast(info to attempt)
            }
            if (!osResolving) {
                osResolving = true
                drainNextResolveLocked()
            }
        }
    }

    private fun drainNextResolveLocked() {
        val nsd = nsdManager
        if (disposed || !started || nsd == null) {
            osResolving = false
            resolveQueue.clear()
            return
        }
        val item = resolveQueue.pollFirst()
        if (item == null) {
            osResolving = false
            return
        }
        val (next, attempt) = item
        val epoch = resolveEpoch
        val finished = AtomicBoolean(false)
        val timeoutRef = AtomicReference<ScheduledFuture<*>?>(null)
        val onDone = {
            if (finished.compareAndSet(false, true)) {
                timeoutRef.getAndSet(null)?.cancel(false)
                synchronized(resolveLock) {
                    // Always advance or release `osResolving` even if `epoch` changed during stop/start!
                    if (!disposed && started && resolveQueue.isNotEmpty()) {
                        drainNextResolveLocked()
                    } else {
                        osResolving = false
                    }
                }
            }
        }
        val resolveListener = object : NsdManager.ResolveListener {
            override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) {
                val shouldRetry = errorCode == NsdManager.FAILURE_ALREADY_ACTIVE &&
                    attempt < 3 &&
                    synchronized(resolveLock) { !disposed && started && epoch == resolveEpoch }
                if (shouldRetry) {
                    mainHandler.postDelayed({
                        val stillValid = synchronized(resolveLock) {
                            !disposed && started && epoch == resolveEpoch
                        }
                        if (stillValid) {
                            enqueueResolve(next, attempt + 1)
                        }
                    }, 250L)
                }
                onDone()
            }

            override fun onServiceResolved(info: NsdServiceInfo) {
                try {
                    synchronized(resolveLock) {
                        if (disposed || !started || epoch != resolveEpoch) return
                    }
                    @Suppress("DEPRECATION")
                    val host = info.host?.hostAddress ?: return
                    val port = info.port
                    if (port <= 0) return
                    val attrs = info.attributes
                    val version = attrs["v"]?.let { String(it, Charsets.UTF_8) }
                    // Only inject compatible SFS v2 peers
                    if (version != "2") return
                    val id = attrs["id"]?.let { String(it, Charsets.UTF_8) } ?: return
                    val name = attrs["name"]?.let { String(it, Charsets.UTF_8) }
                        ?: info.serviceName
                    val os = attrs["os"]?.let { String(it, Charsets.UTF_8) } ?: "other"
                    val form = attrs["form"]?.let { String(it, Charsets.UTF_8) } ?: "desktop"
                    val peer = NsdResolvedPeer(id, name, os, form, host, port)
                    val injectNow = synchronized(resolveLock) {
                        if (disposed || !started || epoch != resolveEpoch) {
                            false
                        } else {
                            resolvedPeers[info.serviceName] = peer
                            true
                        }
                    }
                    if (injectNow) {
                        SfsNative.nativeInjectNsdPeer(id, name, os, form, host, port)
                    }
                } finally {
                    onDone()
                }
            }
        }
        // Watchdog guards against Android 8–13 NsdManager silently dropping resolve callbacks
        // which would otherwise wedge `osResolving = true` permanently for the session.
        runCatching {
            val fut = resolveWatchdog.schedule({
                if (finished.get()) return@schedule
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                    runCatching { nsd.stopServiceResolution(resolveListener) }
                }
                onDone()
            }, RESOLVE_TIMEOUT_MS, TimeUnit.MILLISECONDS)
            timeoutRef.set(fut)
            if (finished.get()) {
                timeoutRef.getAndSet(null)?.cancel(false)
            }
        }
        runCatching {
            @Suppress("DEPRECATION")
            nsd.resolveService(next, resolveListener)
        }.onFailure { onDone() }
    }

    private fun stopNsdDiscoveryLocked() {
        nsdActive = false
        val listener = nsdDiscoveryListener ?: return
        nsdDiscoveryListener = null
        runCatching { nsdManager?.stopServiceDiscovery(listener) }
    }

    companion object {
        private const val TAG = "NetworkHelper"
        private const val RESOLVE_TIMEOUT_MS = 6_000L
        private const val NSD_KEEPALIVE_MS = 4_000L
    }
}
