package app.lss.offline.ui

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import app.lss.offline.LssApplication
import app.lss.offline.data.db.CharacterEntity
import app.lss.offline.data.db.SyncState
import app.lss.offline.data.prefs.PrefsState
import app.lss.offline.data.sync.ConflictResolution
import app.lss.offline.data.sync.SnapshotStatus
import app.lss.offline.data.sync.SyncResult
import app.lss.offline.data.sync.SyncWorker
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive

data class ConflictCharacterUi(
    val id: String,
    val name: String,
    val localUpdatedAt: String?,
    val serverUpdatedAt: String?
)

data class MainUiState(
    val isOnline: Boolean = false,
    val isSyncing: Boolean = false,
    val prefs: PrefsState = PrefsState(false, null, 0L, false, false, null),
    val snapshotStatus: SnapshotStatus = SnapshotStatus(null, 0, false),
    val totalCharacters: Int = 0,
    val dirtyCharacters: Int = 0,
    val conflicts: List<ConflictCharacterUi> = emptyList(),
    val spellsCount: Int = 0,
    val statusBannerMessage: String? = null,
    val currentUrl: String = INITIAL_URL
) {
    companion object {
        const val INITIAL_URL = "https://longstoryshort.app/characters/list/"
    }
}

class MainViewModel(application: Application) : AndroidViewModel(application) {
    private val app = application as LssApplication
    private val json = Json { ignoreUnknownKeys = true }

    private val _spellsCount = MutableStateFlow(0)
    private val _snapshotStatus = MutableStateFlow(app.snapshotManager.getStatus())
    private val _statusBanner = MutableStateFlow<String?>(null)
    private val _currentUrl = MutableStateFlow(MainUiState.INITIAL_URL)

    private val coreSyncFlow = combine(
        app.networkMonitor.isOnline,
        app.syncEngine.isSyncing,
        app.preferences.state,
        app.database.characterDao().observeAll()
    ) { online, syncing, prefs, chars ->
        CoreSyncTuple(online, syncing, prefs, chars)
    }

    private val metaUiFlow = combine(
        _spellsCount,
        _snapshotStatus,
        _statusBanner,
        _currentUrl
    ) { spellsCount, snap, banner, currentUrl ->
        MetaUiTuple(spellsCount, snap, banner, currentUrl)
    }

    val uiState: StateFlow<MainUiState> = combine(coreSyncFlow, metaUiFlow) { core, meta ->
        val conflicts = core.chars.filter { it.syncState == SyncState.CONFLICT }.map { entity ->
            ConflictCharacterUi(
                id = entity.id,
                name = extractCharacterName(entity.rawJson),
                localUpdatedAt = entity.localUpdatedAt,
                serverUpdatedAt = entity.conflictServerUpdatedAt
            )
        }

        MainUiState(
            isOnline = core.online && !core.prefs.forceOfflineMode,
            isSyncing = core.syncing,
            prefs = core.prefs,
            snapshotStatus = meta.snapshotStatus,
            totalCharacters = core.chars.size,
            dirtyCharacters = core.chars.count { it.syncState == SyncState.DIRTY },
            conflicts = conflicts,
            spellsCount = meta.spellsCount,
            statusBannerMessage = meta.banner,
            currentUrl = meta.currentUrl
        )
    }.stateIn(
        scope = viewModelScope,
        started = SharingStarted.WhileSubscribed(5000),
        initialValue = MainUiState()
    )

    init {
        refreshMetadataCounts()
        viewModelScope.launch {
            app.networkMonitor.isOnline.collectLatest { online ->
                if (online && !app.preferences.forceOfflineMode) {
                    kotlinx.coroutines.delay(1500)
                    if (!app.networkMonitor.checkCurrentlyOnline() || app.preferences.forceOfflineMode) return@collectLatest
                    val dirtyCount = app.database.characterDao().getDirty().size
                    if (dirtyCount > 0 && app.preferences.jwt != null) {
                        syncNow(includeSnapshot = false)
                    }
                }
            }
        }
    }

    fun onUrlChanged(url: String) {
        _currentUrl.value = url
    }

    fun onJwtCapturedFromCookies(jwt: String) {
        if (app.preferences.jwt != jwt && !app.preferences.forceOfflineMode) {
            viewModelScope.launch(Dispatchers.IO) {
                app.localApiRouter.handleApiCall("GET", "https://api.longstoryshort.app/auth/user/", "Bearer $jwt", null)
            }
        }
    }

    fun onAuthenticatedSessionActive() {
        val state = uiState.value
        if (!state.isSyncing && state.isOnline &&
            (!state.snapshotStatus.isReady || app.preferences.lastFullSyncAtMs == 0L || state.dirtyCharacters > 0)
        ) {
            syncNow(includeSnapshot = true)
        }
    }

    fun syncNow(includeSnapshot: Boolean = true) {
        if (app.preferences.forceOfflineMode) {
            _statusBanner.value = "Отключите автономный режим для синхронизации"
            return
        }
        if (!app.networkMonitor.checkCurrentlyOnline()) {
            SyncWorker.enqueueWhenOnline(app)
            _statusBanner.value = "Нет интернета — изменения сохранены локально и будут выгружены при подключении"
            return
        }
        viewModelScope.launch {
            _statusBanner.value = "Синхронизация с аккаунтом LSS..."
            when (val res = app.syncEngine.syncAll(includeSnapshot = includeSnapshot)) {
                is SyncResult.Success -> {
                    refreshMetadataCounts()
                    _statusBanner.value = if (res.conflicts > 0) {
                        "Синхронизировано, но обнаружено конфликтов: ${res.conflicts}"
                    } else {
                        "Оффлайн-база готова: персонажей ${res.syncedCharacters}, заклинаний ${res.spellsCount}"
                    }
                }
                SyncResult.AuthRequired -> {
                    _statusBanner.value = "Требуется вход в аккаунт LSS для синхронизации"
                }
                is SyncResult.Error -> {
                    _statusBanner.value = "Ошибка синка: ${res.message}"
                }
            }
        }
    }

    fun toggleForceOffline() {
        app.preferences.forceOfflineMode = !app.preferences.forceOfflineMode
        _statusBanner.value = if (app.preferences.forceOfflineMode) {
            "Включён автономный режим (изменения сохраняются локально)"
        } else {
            SyncWorker.enqueueWhenOnline(app)
            "Автономный режим выключен"
        }
    }

    fun resolveConflict(charId: String, resolution: ConflictResolution) {
        if (app.preferences.forceOfflineMode) {
            _statusBanner.value = "Отключите автономный режим для разрешения конфликта"
            return
        }
        viewModelScope.launch {
            when (val res = app.syncEngine.resolveConflict(charId, resolution)) {
                is SyncResult.Success -> {
                    refreshMetadataCounts()
                    _statusBanner.value = "Конфликт разрешён"
                }
                SyncResult.AuthRequired -> {
                    _statusBanner.value = "Войдите в аккаунт для разрешения конфликта"
                }
                is SyncResult.Error -> {
                    _statusBanner.value = "Ошибка: ${res.message}"
                }
            }
        }
    }

    fun clearBanner() {
        _statusBanner.value = null
    }

    private fun refreshMetadataCounts() {
        viewModelScope.launch(Dispatchers.IO) {
            _spellsCount.value = app.database.spellDao().countAll()
            _snapshotStatus.value = app.snapshotManager.getStatus()
        }
    }

    private fun extractCharacterName(rawJson: String): String {
        val outer = runCatching { json.parseToJsonElement(rawJson).jsonObject }.getOrNull()
        val dataStr = outer?.get("data")?.jsonPrimitive?.content ?: return "Персонаж"
        val dataObj = runCatching { json.parseToJsonElement(dataStr).jsonObject }.getOrNull()
        val nameVal = dataObj?.get("name")?.jsonObject?.get("value")?.jsonPrimitive?.content
        return nameVal?.takeIf { it.isNotBlank() } ?: "Безымянный персонаж"
    }

    private data class CoreSyncTuple(
        val online: Boolean,
        val syncing: Boolean,
        val prefs: PrefsState,
        val chars: List<CharacterEntity>
    )

    private data class MetaUiTuple(
        val spellsCount: Int,
        val snapshotStatus: SnapshotStatus,
        val banner: String?,
        val currentUrl: String
    )
}
