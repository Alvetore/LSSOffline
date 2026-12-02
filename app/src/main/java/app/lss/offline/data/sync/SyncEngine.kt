package app.lss.offline.data.sync

import android.util.Log
import app.lss.offline.BuildConfig
import app.lss.offline.core.CharacterDocumentMerger
import app.lss.offline.core.PatchKind
import app.lss.offline.data.db.AppDatabase
import app.lss.offline.data.db.CharacterEntity
import app.lss.offline.data.db.KvCacheEntity
import app.lss.offline.data.db.SpellEntity
import app.lss.offline.data.db.SyncState
import app.lss.offline.data.prefs.AppPreferences
import java.time.Instant
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive

enum class ConflictResolution {
    USE_LOCAL,
    USE_SERVER,
    KEEP_BOTH
}

sealed class SyncResult {
    data class Success(val syncedCharacters: Int, val conflicts: Int, val spellsCount: Int) : SyncResult()
    data object AuthRequired : SyncResult()
    data class Error(val message: String) : SyncResult()
}

class SyncEngine(
    private val db: AppDatabase,
    private val api: LssApiClient,
    private val snapshotManager: SnapshotManager,
    private val prefs: AppPreferences
) {
    private val json = Json { ignoreUnknownKeys = true }
    private val syncMutex = Mutex()

    private val _isSyncing = MutableStateFlow(false)
    val isSyncing: StateFlow<Boolean> = _isSyncing.asStateFlow()

    suspend fun applyLocalPatch(charId: String, patchBodyJson: String): String =
        withContext(Dispatchers.IO) {
            val dao = db.characterDao()
            val existing = dao.getById(charId)
            if (existing != null &&
                existing.syncState == SyncState.SYNCED &&
                CharacterDocumentMerger.isNoOpPatch(existing.rawJson, patchBodyJson)
            ) {
                val updatedAt = existing.baseUpdatedAt ?: Instant.now().toString()
                return@withContext """{"_id":"$charId","updatedAt":"$updatedAt"}"""
            }
            val nowIso = Instant.now().toString()
            val merged = CharacterDocumentMerger.applyLocalPatch(
                existingCharJson = existing?.rawJson,
                charId = charId,
                patchBodyJson = patchBodyJson,
                nowIso = nowIso
            )

            val updatedMeta = if (merged.patchKind == PatchKind.METADATA) {
                CharacterDocumentMerger.mergePendingMetadata(
                    existingMetadataJson = existing?.pendingMetadataJson,
                    newKeys = merged.metadataKeys
                )
            } else {
                existing?.pendingMetadataJson
            }

            val newEntity = CharacterEntity(
                id = charId,
                rawJson = merged.mergedCharacterJson,
                baseServerJson = existing?.baseServerJson ?: existing?.rawJson,
                baseUpdatedAt = existing?.baseUpdatedAt
                    ?: CharacterDocumentMerger.extractUpdatedAt(existing?.rawJson.orEmpty()),
                localUpdatedAt = nowIso,
                hasPendingSheetPatch = (existing?.hasPendingSheetPatch == true) ||
                    merged.patchKind == PatchKind.SHEET,
                pendingMetadataJson = updatedMeta,
                syncState = if (existing?.syncState == SyncState.CONFLICT) {
                    SyncState.CONFLICT
                } else {
                    SyncState.DIRTY
                },
                conflictServerJson = existing?.conflictServerJson,
                conflictServerUpdatedAt = existing?.conflictServerUpdatedAt,
                sortOrder = existing?.sortOrder ?: 0
            )
            dao.upsert(newEntity)
            merged.syntheticResponseJson
        }

    suspend fun recordLiveServerCharacter(charId: String, rawCharJson: String) =
        withContext(Dispatchers.IO) {
            val dao = db.characterDao()
            val existing = dao.getById(charId)
            if (existing != null && existing.syncState != SyncState.SYNCED) {
                return@withContext
            }
            val updatedAt = CharacterDocumentMerger.extractUpdatedAt(rawCharJson)
            dao.upsert(
                CharacterEntity(
                    id = charId,
                    rawJson = rawCharJson,
                    baseServerJson = rawCharJson,
                    baseUpdatedAt = updatedAt,
                    localUpdatedAt = updatedAt,
                    hasPendingSheetPatch = false,
                    pendingMetadataJson = null,
                    syncState = SyncState.SYNCED,
                    sortOrder = existing?.sortOrder ?: 0
                )
            )
        }

    suspend fun tryImmediateLivePatch(charId: String, patchBodyJson: String, jwt: String?): String? {
        if (jwt.isNullOrBlank() || prefs.forceOfflineMode) return null
        val existing = db.characterDao().getById(charId)
        if (existing?.syncState == SyncState.CONFLICT) return null
        return runCatching {
            val serverResp = api.patchApi("/character/$charId/", patchBodyJson, jwt)
            val newUpdatedAt = CharacterDocumentMerger.extractUpdatedAt(serverResp)
            if (newUpdatedAt != null) {
                val updated = db.characterDao().getById(charId)
                if (updated != null) {
                    db.characterDao().upsert(
                        updated.copy(
                            baseUpdatedAt = newUpdatedAt,
                            baseServerJson = updated.rawJson,
                            hasPendingSheetPatch = false,
                            pendingMetadataJson = null,
                            syncState = SyncState.SYNCED
                        )
                    )
                }
            }
            serverResp
        }.onFailure { err ->
            if (err is ApiHttpException && err.statusCode == 401) {
                prefs.authRequired = true
            }
        }.getOrNull()
    }

    suspend fun syncAll(includeSnapshot: Boolean = true): SyncResult = syncMutex.withLock {
        _isSyncing.value = true
        return@withLock try {
            withContext(Dispatchers.IO) {
                prefs.lastSyncError = null
                if (BuildConfig.DEBUG) Log.i("LssSync", "syncAll started (includeSnapshot=$includeSnapshot)")
                val jwt = prefs.jwt ?: run {
                    prefs.authRequired = true
                    return@withContext SyncResult.AuthRequired
                }

                // 1. Validate JWT and cache user profile
                val userJson = try {
                    api.getApi("/auth/user/", jwt)
                } catch (e: ApiHttpException) {
                    if (e.statusCode == 401) {
                        prefs.authRequired = true
                        prefs.lastSyncError = "Сессия LSS истекла — войдите повторно"
                        return@withContext SyncResult.AuthRequired
                    }
                    throw e
                }
                prefs.authRequired = false
                cacheKv("/auth/user/", userJson)
                if (BuildConfig.DEBUG) Log.i("LssSync", "Authenticated user cached")

                // 2. Flush any dirty offline character edits safely
                flushDirtyInternal(jwt)

                // 3. Pull auxiliary account endpoints
                fetchAndCacheKv("/auth/limits/", jwt, required = false)
                fetchAndCacheKv("/auth/tier/", jwt, required = false)
                fetchAndCacheKv("/tag/list/", jwt, required = false)
                fetchAndCacheKv("/messenger/list/", jwt, required = false)
                fetchAndCacheKv("/character-dataset/list/", jwt, required = false)

                // 4. Pull full character list and individual character docs
                val listJson = api.getApi("/character/list/", jwt)
                val listArr = json.parseToJsonElement(listJson).jsonArray
                if (BuildConfig.DEBUG) Log.i("LssSync", "Fetched character list: count=${listArr.size}")
                val serverIds = mutableListOf<String>()
                val charDao = db.characterDao()

                listArr.forEachIndexed { index, element ->
                    val id = (element as? JsonObject)?.get("_id")?.jsonPrimitive?.content ?: return@forEachIndexed
                    serverIds.add(id)
                    val fullJson = api.getApi("/character/$id/", jwt)
                    fetchAndCacheKv("/character/$id/permissions/", jwt, required = false)
                    fetchAndCacheKv("/vortex/character/$id/groups", jwt, required = false)
                    // NOTE: /character-api/v1/sheets/$id/events is a long-lived SSE stream; never buffer it during sync

                    val existing = charDao.getById(id)
                    if (existing != null && existing.syncState != SyncState.SYNCED) {
                        charDao.upsert(existing.copy(sortOrder = index))
                    } else {
                        val updatedAt = CharacterDocumentMerger.extractUpdatedAt(fullJson)
                        charDao.upsert(
                            CharacterEntity(
                                id = id,
                                rawJson = fullJson,
                                baseServerJson = fullJson,
                                baseUpdatedAt = updatedAt,
                                localUpdatedAt = updatedAt,
                                hasPendingSheetPatch = false,
                                pendingMetadataJson = null,
                                syncState = SyncState.SYNCED,
                                sortOrder = index
                            )
                        )
                    }
                }

                if (serverIds.isEmpty()) {
                    charDao.deleteAllSynced()
                } else {
                    charDao.deleteSyncedNotIn(serverIds)
                }

                // 5. Prefetch spells and avatars
                prefetchSpellsAndAvatars(jwt, userJson)
                if (BuildConfig.DEBUG) Log.i("LssSync", "Spells & avatars prefetched")

                // 6. Prefetch Gatsby frontend snapshot (both Interactive & Classic sheets)
                if (includeSnapshot) {
                    val snap = snapshotManager.ensureLatestSnapshot()
                    if (BuildConfig.DEBUG) Log.i("LssSync", "Snapshot ready: hash=${snap.hash}, assets=${snap.assetCount}")
                }

                prefs.lastFullSyncAtMs = System.currentTimeMillis()
                prefs.lastSyncError = null

                val conflicts = charDao.getConflicts().size
                val spellsCount = db.spellDao().countAll()
                if (BuildConfig.DEBUG) Log.i("LssSync", "syncAll finished: chars=${charDao.getAll().size}, spells=$spellsCount, conflicts=$conflicts")
                SyncResult.Success(
                    syncedCharacters = charDao.getAll().size,
                    conflicts = conflicts,
                    spellsCount = spellsCount
                )
            }
        } catch (e: ApiHttpException) {
            if (BuildConfig.DEBUG) Log.e("LssSync", "syncAll HTTP error ${e.statusCode}: ${e.errorBody}")
            if (e.statusCode == 401) {
                prefs.authRequired = true
                prefs.lastSyncError = "Сессия LSS истекла — войдите повторно"
                SyncResult.AuthRequired
            } else {
                val msg = "Ошибка сервера (${e.statusCode})"
                prefs.lastSyncError = msg
                SyncResult.Error(msg)
            }
        } catch (e: Exception) {
            if (BuildConfig.DEBUG) Log.e("LssSync", "syncAll failed", e)
            val msg = e.message ?: "Ошибка синхронизации"
            prefs.lastSyncError = msg
            SyncResult.Error(msg)
        } finally {
            _isSyncing.value = false
        }
    }

    suspend fun flushDirtyOnly(): SyncResult = syncMutex.withLock {
        _isSyncing.value = true
        return@withLock try {
            withContext(Dispatchers.IO) {
                val jwt = prefs.jwt ?: run {
                    prefs.authRequired = true
                    return@withContext SyncResult.AuthRequired
                }
                flushDirtyInternal(jwt)
                prefs.lastSyncError = null
                SyncResult.Success(
                    syncedCharacters = db.characterDao().getAll().size,
                    conflicts = db.characterDao().getConflicts().size,
                    spellsCount = db.spellDao().countAll()
                )
            }
        } catch (e: ApiHttpException) {
            if (e.statusCode == 401) {
                prefs.authRequired = true
                SyncResult.AuthRequired
            } else {
                prefs.lastSyncError = "Ошибка выгрузки (${e.statusCode})"
                SyncResult.Error("Ошибка выгрузки (${e.statusCode})")
            }
        } catch (e: Exception) {
            prefs.lastSyncError = e.message
            SyncResult.Error(e.message ?: "Ошибка выгрузки")
        } finally {
            _isSyncing.value = false
        }
    }

    suspend fun resolveConflict(charId: String, resolution: ConflictResolution): SyncResult =
        syncMutex.withLock {
            _isSyncing.value = true
            return@withLock try {
                withContext(Dispatchers.IO) {
                    val jwt = prefs.jwt ?: return@withContext SyncResult.AuthRequired
                    val dao = db.characterDao()
                    val entity = dao.getById(charId) ?: return@withContext SyncResult.Error("Персонаж не найден")

                    when (resolution) {
                        ConflictResolution.USE_SERVER -> {
                            val serverJson = entity.conflictServerJson
                                ?: api.getApi("/character/$charId/", jwt)
                            val updatedAt = CharacterDocumentMerger.extractUpdatedAt(serverJson)
                            dao.upsert(
                                entity.copy(
                                    rawJson = serverJson,
                                    baseServerJson = serverJson,
                                    baseUpdatedAt = updatedAt,
                                    localUpdatedAt = updatedAt,
                                    hasPendingSheetPatch = false,
                                    pendingMetadataJson = null,
                                    syncState = SyncState.SYNCED,
                                    conflictServerJson = null,
                                    conflictServerUpdatedAt = null
                                )
                            )
                        }

                        ConflictResolution.USE_LOCAL -> {
                            val serverUpdatedAt = entity.conflictServerUpdatedAt
                                ?: CharacterDocumentMerger.extractUpdatedAt(api.getApi("/character/$charId/", jwt))
                            pushCharacterPatches(entity, serverUpdatedAt, jwt)
                        }

                        ConflictResolution.KEEP_BOTH -> {
                            // 1. Create a new character on LSS for the offline changes
                            val createdJson = api.postApi("/character/create/", "{}", jwt)
                            val newId = CharacterDocumentMerger.extractId(createdJson)
                                ?: error("Server did not return _id for /character/create/")
                            val createdUpdatedAt = CharacterDocumentMerger.extractUpdatedAt(createdJson)
                            val copyEntity = entity.copy(
                                id = newId,
                                baseUpdatedAt = createdUpdatedAt
                            )
                            pushCharacterPatches(copyEntity, createdUpdatedAt, jwt)

                            // 2. Restore original character from server
                            val serverJson = entity.conflictServerJson
                                ?: api.getApi("/character/$charId/", jwt)
                            val updatedAt = CharacterDocumentMerger.extractUpdatedAt(serverJson)
                            dao.upsert(
                                entity.copy(
                                    rawJson = serverJson,
                                    baseServerJson = serverJson,
                                    baseUpdatedAt = updatedAt,
                                    localUpdatedAt = updatedAt,
                                    hasPendingSheetPatch = false,
                                    pendingMetadataJson = null,
                                    syncState = SyncState.SYNCED,
                                    conflictServerJson = null,
                                    conflictServerUpdatedAt = null
                                )
                            )
                        }
                    }

                    SyncResult.Success(
                        syncedCharacters = dao.getAll().size,
                        conflicts = dao.getConflicts().size,
                        spellsCount = db.spellDao().countAll()
                    )
                }
            } catch (e: ApiHttpException) {
                if (e.statusCode == 401) SyncResult.AuthRequired else SyncResult.Error("Ошибка (${e.statusCode})")
            } catch (e: Exception) {
                SyncResult.Error(e.message ?: "Ошибка разрешения конфликта")
            } finally {
                _isSyncing.value = false
            }
        }

    private suspend fun flushDirtyInternal(jwt: String) {
        val dao = db.characterDao()
        val dirtyList = dao.getDirty()
        for (entity in dirtyList) {
            val serverJson = api.getApi("/character/${entity.id}/", jwt)
            val serverUpdatedAt = CharacterDocumentMerger.extractUpdatedAt(serverJson)

            if (!entity.baseUpdatedAt.isNullOrBlank() &&
                !serverUpdatedAt.isNullOrBlank() &&
                serverUpdatedAt != entity.baseUpdatedAt
            ) {
                dao.upsert(
                    entity.copy(
                        syncState = SyncState.CONFLICT,
                        conflictServerJson = serverJson,
                        conflictServerUpdatedAt = serverUpdatedAt
                    )
                )
                continue
            }

            try {
                pushCharacterPatches(entity, serverUpdatedAt ?: entity.baseUpdatedAt, jwt)
            } catch (e: ApiHttpException) {
                if (e.statusCode in setOf(409, 412)) {
                    val latestServer = runCatching { api.getApi("/character/${entity.id}/", jwt) }.getOrNull()
                    dao.upsert(
                        entity.copy(
                            syncState = SyncState.CONFLICT,
                            conflictServerJson = latestServer,
                            conflictServerUpdatedAt = latestServer?.let { CharacterDocumentMerger.extractUpdatedAt(it) }
                        )
                    )
                } else {
                    throw e
                }
            }
        }
    }

    private suspend fun pushCharacterPatches(
        entity: CharacterEntity,
        initialServerUpdatedAt: String?,
        jwt: String
    ) {
        var currentUpdatedAt = initialServerUpdatedAt
        if (entity.hasPendingSheetPatch) {
            val sheetBody = CharacterDocumentMerger.buildSheetPatchBody(entity.rawJson, currentUpdatedAt)
            val resp = api.patchApi("/character/${entity.id}/", sheetBody, jwt)
            currentUpdatedAt = CharacterDocumentMerger.extractUpdatedAt(resp) ?: currentUpdatedAt
        }
        if (!entity.pendingMetadataJson.isNullOrBlank()) {
            val metaBody = CharacterDocumentMerger.buildMetadataPatchBody(
                entity.pendingMetadataJson,
                currentUpdatedAt
            )
            val resp = api.patchApi("/character/${entity.id}/", metaBody, jwt)
            currentUpdatedAt = CharacterDocumentMerger.extractUpdatedAt(resp) ?: currentUpdatedAt
        }
        val freshJson = runCatching { api.getApi("/character/${entity.id}/", jwt) }.getOrNull()
            ?: entity.rawJson
        val finalUpdatedAt = CharacterDocumentMerger.extractUpdatedAt(freshJson) ?: currentUpdatedAt
        db.characterDao().upsert(
            entity.copy(
                rawJson = freshJson,
                baseServerJson = freshJson,
                baseUpdatedAt = finalUpdatedAt,
                localUpdatedAt = finalUpdatedAt,
                hasPendingSheetPatch = false,
                pendingMetadataJson = null,
                syncState = SyncState.SYNCED,
                conflictServerJson = null,
                conflictServerUpdatedAt = null
            )
        )
    }

    private suspend fun prefetchSpellsAndAvatars(jwt: String, userJson: String) {
        val spellEntities = mutableListOf<SpellEntity>()

        val allClasses = "artificer,bard,cleric,druid,paladin,ranger,sorcerer,warlock,wizard"
        for (edition in listOf("2014", "2024")) {
            val availPath = "/spells/available/?classes=$allClasses&characterId=&edition=$edition"
            runCatching {
                val raw = api.getApi(availPath, jwt)
                cacheKv("/spells/available/all/$edition", raw)
                collectSpellsFromNestedArray(raw, edition, spellEntities)
            }.onFailure { err ->
                if (BuildConfig.DEBUG) Log.w("LssSync", "Failed to prefetch $availPath: ${err.message}")
            }
        }
        runCatching {
            val raw = api.getApi("/spells/custom/", jwt)
            cacheKv("/spells/custom/", raw)
            collectSpellsFromFlatArray(raw, "custom", spellEntities)
        }
        fetchAndCacheKv("/spells/classes/", jwt, required = false)
        fetchAndCacheKv("/spells/classes/?characterId=&edition=2014", jwt, required = false)
        fetchAndCacheKv("/spells/classes/?characterId=&edition=2024", jwt, required = false)

        val avatarUrls = linkedSetOf<String>()
        Regex("""https://[^"\s\\]+""").findAll(userJson).forEach { match ->
            val candidate = match.value
            if (candidate.contains("avatar", ignoreCase = true) ||
                candidate.contains("yandex.net", ignoreCase = true)
            ) {
                avatarUrls.add(candidate)
            }
        }

        val idsByEdition = mutableMapOf<String, MutableSet<String>>()
        val slugsByEdition = mutableMapOf<String, MutableSet<String>>()
        for (charEntity in db.characterDao().getAll()) {
            val reqs = CharacterDocumentMerger.extractAssetRequirements(charEntity.rawJson)
            avatarUrls.addAll(reqs.avatarUrls)
            if (reqs.spellIds.isNotEmpty()) {
                idsByEdition.getOrPut(reqs.edition) { linkedSetOf() }.addAll(reqs.spellIds)
            }
            if (reqs.spellSlugs.isNotEmpty()) {
                slugsByEdition.getOrPut(reqs.edition) { linkedSetOf() }.addAll(reqs.spellSlugs)
            }
        }

        for ((edition, ids) in idsByEdition) {
            for (batch in ids.chunked(60)) {
                val joined = batch.joinToString(",")
                runCatching {
                    val raw = api.getApi("/spells/list/?ids=$joined&full=true&description=true&edition=$edition", jwt)
                    collectSpellsFromNestedArray(raw, edition, spellEntities)
                }
            }
        }
        for ((edition, slugs) in slugsByEdition) {
            for (batch in slugs.chunked(60)) {
                val joined = batch.joinToString(",")
                runCatching {
                    val raw = api.getApi("/spells/by-slug/?slugs=$joined&edition=$edition", jwt)
                    collectSpellsFromFlatArray(raw, edition, spellEntities)
                }
            }
        }

        if (spellEntities.isNotEmpty()) {
            db.spellDao().upsertAll(spellEntities)
        }
        snapshotManager.ensureAvatarsCached(avatarUrls)
    }

    private fun collectSpellsFromFlatArray(
        rawJson: String,
        edition: String,
        out: MutableList<SpellEntity>
    ) {
        val arr = runCatching { json.parseToJsonElement(rawJson).jsonArray }.getOrNull() ?: return
        for (elem in arr) {
            val obj = elem as? JsonObject ?: continue
            toSpellEntity(obj, edition)?.let { out.add(it) }
        }
    }

    private fun collectSpellsFromNestedArray(
        rawJson: String,
        edition: String,
        out: MutableList<SpellEntity>
    ) {
        val outer = runCatching { json.parseToJsonElement(rawJson).jsonArray }.getOrNull() ?: return
        for (bucket in outer) {
            val inner = bucket as? JsonArray ?: continue
            for (elem in inner) {
                val obj = elem as? JsonObject ?: continue
                toSpellEntity(obj, edition)?.let { out.add(it) }
            }
        }
    }

    private fun toSpellEntity(obj: JsonObject, edition: String): SpellEntity? {
        val id = obj["_id"]?.jsonPrimitive?.content
            ?: obj["id"]?.jsonPrimitive?.content
            ?: return null
        val slug = obj["slug"]?.jsonPrimitive?.content.orEmpty()
        return SpellEntity(
            cacheKey = "$edition:$id",
            spellId = id,
            slug = slug,
            edition = edition,
            rawJson = json.encodeToString(JsonObject.serializer(), obj)
        )
    }

    private suspend fun fetchAndCacheKv(path: String, jwt: String, required: Boolean) {
        try {
            val raw = api.getApi(path, jwt)
            cacheKv(path, raw)
        } catch (e: ApiHttpException) {
            if (required || e.statusCode == 401) throw e
        } catch (e: Exception) {
            if (required) throw e
        }
    }

    private suspend fun cacheKv(key: String, rawJson: String) {
        db.kvCacheDao().upsert(
            KvCacheEntity(
                cacheKey = key,
                rawJson = rawJson,
                updatedAtMs = System.currentTimeMillis()
            )
        )
    }
}
