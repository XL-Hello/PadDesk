package com.paddesk.client

import com.paddesk.client.ffi.FfiException
import com.paddesk.client.ffi.FfiSessionInfo
import com.paddesk.client.ffi.PadDeskSession
import java.util.concurrent.Executors
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

internal data class ActiveSessionMeta(
    val hostIdHex: String,
    val hostName: String,
    val address: String,
    val isUsb: Boolean,
)

internal class ActiveSession(val session: PadDeskSession, val info: FfiSessionInfo) {
    val meta = ActiveSessionMeta(info.hostIdHex, info.hostName, info.address, info.isUsb)
}

internal object ActiveSessionStore {
    private val lifecycle = Mutex()
    val videoDispatcher = Executors.newSingleThreadExecutor { Thread(it, "paddesk-video-feed") }.asCoroutineDispatcher()
    @Volatile var current: ActiveSession? = null
        private set
    private val mutable = MutableStateFlow<ActiveSessionMeta?>(null)
    val state: StateFlow<ActiveSessionMeta?> = mutable.asStateFlow()

    suspend fun publish(session: ActiveSession): Boolean = lifecycle.withLock {
        if (current != null) return@withLock false
        current = session
        mutable.value = session.meta
        true
    }

    suspend fun disconnect(expected: ActiveSession? = null, reclaimNow: Boolean = true) = lifecycle.withLock {
        val active = current ?: return@withLock
        if (expected != null && expected !== active) return@withLock
        current = null
        // Standby and a client switch can proceed once the old display and its
        // listener socket have actually been released.
        try {
            withContext(Dispatchers.IO + NonCancellable) { active.session.closeDisplay(reclaimNow) }
        } finally {
            mutable.value = null
        }
    }

    suspend fun checkConnection() {
        val entry = current ?: return
        try {
            // The home screen has no decoder. A nonblocking read checks for remote closure
            // and shares the feeder thread so a resumed decoder never races the poll.
            withContext(videoDispatcher) {
                if (current === entry) entry.session.nextVideoFrame(0u)
            }
        } catch (_: FfiException.SessionClosed) {
            disconnect(entry)
        } catch (error: IllegalStateException) {
            if (current === entry) throw error
        }
    }
}
