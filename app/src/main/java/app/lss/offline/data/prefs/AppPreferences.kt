package app.lss.offline.data.prefs

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

data class PrefsState(
    val hasJwt: Boolean,
    val activeSnapshotHash: String?,
    val lastFullSyncAtMs: Long,
    val forceOfflineMode: Boolean,
    val authRequired: Boolean,
    val lastSyncError: String?
)

class AppPreferences(
    context: Context,
    prefsName: String = "lss_offline_prefs"
) {
    private val prefs = context.getSharedPreferences(prefsName, Context.MODE_PRIVATE)

    private val _state = MutableStateFlow(readState())
    val state: StateFlow<PrefsState> = _state.asStateFlow()

    var jwt: String?
        get() = prefs.getString(KEY_JWT, null)?.takeIf { it.isNotBlank() }
        set(value) {
            prefs.edit()
                .putString(KEY_JWT, value)
                .apply()
            refresh()
        }

    var activeSnapshotHash: String?
        get() = prefs.getString(KEY_SNAPSHOT_HASH, null)?.takeIf { it.isNotBlank() }
        set(value) {
            prefs.edit().putString(KEY_SNAPSHOT_HASH, value).apply()
            refresh()
        }

    var lastFullSyncAtMs: Long
        get() = prefs.getLong(KEY_LAST_SYNC_MS, 0L)
        set(value) {
            prefs.edit().putLong(KEY_LAST_SYNC_MS, value).apply()
            refresh()
        }

    var forceOfflineMode: Boolean
        get() = prefs.getBoolean(KEY_FORCE_OFFLINE, false)
        set(value) {
            prefs.edit().putBoolean(KEY_FORCE_OFFLINE, value).apply()
            refresh()
        }

    var authRequired: Boolean
        get() = prefs.getBoolean(KEY_AUTH_REQUIRED, false)
        set(value) {
            prefs.edit().putBoolean(KEY_AUTH_REQUIRED, value).apply()
            refresh()
        }

    var lastSyncError: String?
        get() = prefs.getString(KEY_LAST_SYNC_ERROR, null)
        set(value) {
            prefs.edit().putString(KEY_LAST_SYNC_ERROR, value).apply()
            refresh()
        }

    fun clearAuth() {
        check(prefs.edit()
            .remove(KEY_JWT)
            .putBoolean(KEY_AUTH_REQUIRED, true)
            .commit()) { "Не удалось отключить старую сессию" }
        refresh()
    }

    private fun readState() = PrefsState(
        hasJwt = !prefs.getString(KEY_JWT, null).isNullOrBlank(),
        activeSnapshotHash = prefs.getString(KEY_SNAPSHOT_HASH, null)?.takeIf { it.isNotBlank() },
        lastFullSyncAtMs = prefs.getLong(KEY_LAST_SYNC_MS, 0L),
        forceOfflineMode = prefs.getBoolean(KEY_FORCE_OFFLINE, false),
        authRequired = prefs.getBoolean(KEY_AUTH_REQUIRED, false),
        lastSyncError = prefs.getString(KEY_LAST_SYNC_ERROR, null)
    )

    private fun refresh() {
        _state.value = readState()
    }

    companion object {
        private const val KEY_JWT = "jwt"
        private const val KEY_SNAPSHOT_HASH = "active_snapshot_hash"
        private const val KEY_LAST_SYNC_MS = "last_full_sync_ms"
        private const val KEY_FORCE_OFFLINE = "force_offline_mode"
        private const val KEY_AUTH_REQUIRED = "auth_required"
        private const val KEY_LAST_SYNC_ERROR = "last_sync_error"
    }
}
