package io.github.jedipunkz.comlink.conn

import io.github.jedipunkz.comlink.data.DEVICE_KEY
import io.github.jedipunkz.comlink.data.DeviceKey
import io.github.jedipunkz.comlink.data.Host
import io.github.jedipunkz.comlink.data.KeyRepository
import io.github.jedipunkz.comlink.data.NO_KEY
import io.github.jedipunkz.comlink.data.Sealer
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.comlink_ffi.ComlinkHost
import uniffi.comlink_ffi.HostKeyPromptInfo
import uniffi.comlink_ffi.HostKeyVerifier
import uniffi.comlink_ffi.HostListener
import uniffi.comlink_ffi.HostSettings
import uniffi.comlink_ffi.HostStatus

sealed interface LinkState {
    data object Connecting : LinkState
    data class Connected(val agentVersion: String) : LinkState
    data class Disconnected(val reason: String, val retryInMs: Long) : LinkState
    /** Stopped for good (host key, authentication, agent version). */
    data class Failed(val message: String) : LinkState
}

/** A question for the user about a host key seen for the first time. */
class HostKeyQuestion(val prompt: HostKeyPromptInfo) {
    internal val answer = CompletableDeferred<Boolean>()
    fun answer(trust: Boolean) {
        answer.complete(trust)
    }
}

/** One connection to a host, shared by every screen that uses it. */
class HostConnection internal constructor(val host: Host) : HostListener {
    private val _state = MutableStateFlow<LinkState>(LinkState.Connecting)
    val state: StateFlow<LinkState> = _state
    internal lateinit var client: ComlinkHost

    /** Null if connecting failed before the library accepted the settings. */
    val ffi: ComlinkHost? get() = if (::client.isInitialized) client else null

    override fun onStatus(status: HostStatus) {
        _state.value = when (status) {
            is HostStatus.Connected -> LinkState.Connected(status.agentVersion)
            is HostStatus.Disconnected -> LinkState.Disconnected(status.reason, status.retryInMs.toLong())
            is HostStatus.Fatal -> LinkState.Failed(status.message)
        }
    }

    internal fun fail(message: String) {
        _state.value = LinkState.Failed(message)
    }

    internal fun closeClient() {
        if (::client.isInitialized) client.close()
    }
}

/**
 * Open host connections, one per host, kept for the life of the process.
 * Unknown host keys are put to the user through [questions].
 */
class Connections(
    private val key: DeviceKey,
    private val keys: KeyRepository,
    private val knownHostsPath: String,
) : HostKeyVerifier {
    private val open = mutableMapOf<String, HostConnection>()
    /** One per host: callers of [get] for the same host connect one at a time (#38). */
    private val connecting = mutableMapOf<String, Mutex>()
    private val _generations = MutableStateFlow<Map<String, Int>>(emptyMap())

    /**
     * Bumped for a host each time its connection is closed. Screens that
     * hold a connection watch it and call [get] again, so they all move to
     * the new connection (#39).
     */
    val generations: StateFlow<Map<String, Int>> = _generations
    private val _questions = MutableStateFlow<HostKeyQuestion?>(null)
    /** The host key question shown now; others wait their turn. */
    val questions: StateFlow<HostKeyQuestion?> = _questions
    /** One question at a time, so a second one cannot replace the first (#40). */
    private val asking = Mutex()

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var pauseJob: Job? = null
    /** Connections are paused: the app has been in the background a while. */
    private var paused = false

    /**
     * The app left the foreground. After [PAUSE_DELAY_MS] every connection
     * disconnects and stops reconnecting and pinging, to save battery. The
     * sessions keep running on the server. Call on the main thread.
     */
    fun onBackground() {
        pauseJob?.cancel()
        pauseJob = scope.launch {
            delay(PAUSE_DELAY_MS)
            val all = synchronized(open) {
                paused = true
                open.values.toList()
            }
            all.forEach { it.ffi?.pause() }
        }
    }

    /**
     * The app is in the foreground again: reconnect paused connections now.
     * Attached sessions catch up on what they missed. Call on the main thread.
     */
    fun onForeground() {
        pauseJob?.cancel()
        pauseJob = null
        val all = synchronized(open) {
            if (!paused) return
            paused = false
            open.values.toList()
        }
        all.forEach { it.ffi?.resume() }
    }

    /**
     * The connection to [host], connecting if needed. Concurrent callers for
     * the same host share one connection.
     */
    suspend fun get(host: Host): HostConnection {
        val lock = synchronized(open) { connecting.getOrPut(host.id) { Mutex() } }
        return lock.withLock {
            synchronized(open) {
                open[host.id]?.takeIf { it.host == host && it.state.value !is LinkState.Failed }
            } ?: connect(host)
        }
    }

    private suspend fun connect(host: Host): HostConnection {
        synchronized(open) { open.remove(host.id) }?.closeClient()
        val generation = _generations.value[host.id]
        val conn = HostConnection(host)
        // Not cancellable: a caller that goes away mid-connect must not
        // leave a connection that is in no map and is never closed.
        withContext(NonCancellable + Dispatchers.IO) {
            try {
                val privateKey = when (host.keyId) {
                    NO_KEY -> null
                    DEVICE_KEY -> key.privateKey()
                    else -> Sealer.open(
                        keys.get(host.keyId)?.sealedPrivateKey
                            ?: error("The key chosen for this host was deleted; edit the host."),
                    )
                }
                conn.client = ComlinkHost.connect(
                    HostSettings(
                        host = host.hostname,
                        port = host.port.toUInt(),
                        user = host.user,
                        agentCommand = host.agentCommand,
                        privateKeyOpenssh = privateKey,
                        password = host.sealedPassword?.let(Sealer::open),
                        knownHostsPath = knownHostsPath,
                    ),
                    this@Connections,
                    conn,
                )
            } catch (e: Exception) {
                conn.fail(e.message ?: e.toString())
            }
        }
        // Closed while connecting (host edited or deleted, Retry): drop this
        // one; the screens ask again for the new generation.
        val current = synchronized(open) {
            (_generations.value[host.id] == generation).also {
                if (it) {
                    open[host.id] = conn
                    // Opened in the background (a screen asked again): stay
                    // offline until the app returns.
                    if (paused) conn.ffi?.pause()
                }
            }
        }
        if (!current) {
            conn.closeClient()
            conn.fail("Closed")
        }
        return conn
    }

    /**
     * Disconnect from a host (it was edited, deleted or failed). Screens
     * still showing it reconnect through [generations].
     */
    fun close(hostId: String) {
        val conn = synchronized(open) {
            _generations.update { it + (hostId to (it[hostId] ?: 0) + 1) }
            open.remove(hostId)
        }
        conn?.closeClient()
    }

    /** Called by the library on a background thread; waits for the user. */
    /**
     * Called on a background thread. Waits until earlier questions are
     * answered, then shows this one; the timeout starts when it is shown.
     */
    override fun trustNewHost(prompt: HostKeyPromptInfo): Boolean = runBlocking {
        asking.withLock {
            val question = HostKeyQuestion(prompt)
            _questions.value = question
            try {
                withTimeoutOrNull(QUESTION_TIMEOUT_MS) { question.answer.await() } ?: false
            } finally {
                _questions.compareAndSet(question, null)
            }
        }
    }

    private companion object {
        const val QUESTION_TIMEOUT_MS = 120_000L
        /** Short trips to another app (e.g. to copy text) keep the connection. */
        const val PAUSE_DELAY_MS = 60_000L
    }
}
