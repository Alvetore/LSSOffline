package app.lss.offline.data.sync

import android.util.Log
import androidx.room.withTransaction
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.NonCancellable
import kotlinx.serialization.json.JsonPrimitive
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
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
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

    // Only the active account lives in the observable tables. Internal keys never
    // start with '/', so the API cache cannot serve a parked character.
    private suspend fun selectAccount(profile: String?, token: String?) {
        val next = profile?.let { requireNotNull(CharacterDocumentMerger.extractId(it)) }
        val cache = db.kvCacheDao()
        val dao = db.characterDao()
        val previous = cache.get("/auth/user/")?.rawJson?.let(CharacterDocumentMerger::extractId)
        if (previous != next || token == null) {
            // Legacy databases may have characters but no profile yet. Adopt them only
            // when authenticating with the credential that was already stored.
            if (previous != null || token == null || prefs.jwt != token) {
                val prefix = previous?.let { "parked:" + it.length + ":" + it + ":" }
                    ?: "unassigned:" + java.util.UUID.randomUUID() + ":"
                for (row in dao.getAll()) {
                    cacheKv(prefix + row.id, json.encodeToString(CharacterEntity.serializer(), row))
                }
                dao.clearAll()
            }
            db.spellDao().deleteAll()
            cache.clearApiCache()
            if (next != null) {
                val prefix = "parked:" + next.length + ":" + next + ":"
                for (key in cache.getAllKeys().filter { it.startsWith(prefix) }) {
                    val raw = checkNotNull(cache.get(key)).rawJson
                    dao.upsert(json.decodeFromString(CharacterEntity.serializer(), raw))
                    cache.delete(key)
                }
            }
            prefs.lastFullSyncAtMs = 0
        }
        if (profile != null) cacheKv("/auth/user/", profile)
    }

    suspend fun changeSession(expected: String?, token: String?, profile: String?) = syncMutex.withLock {
        withContext(NonCancellable + Dispatchers.IO) {
            check(prefs.jwt == expected || (token != null && prefs.jwt == token)) { "Сессия изменена" }
            db.withTransaction {
                selectAccount(profile, token)
                // Clear the old credential before publishing a different account.
                if (prefs.jwt != token) prefs.clearAuth()
            }
            prefs.jwt = token
            prefs.authRequired = token == null
        }
    }

    suspend fun applyLocalPatch(charId: String, patchBodyJson: String, session: String? = prefs.jwt): String =
        db.withTransaction {
            check(session != null && session == prefs.jwt) { "Сессия изменена" }
            val dao = db.characterDao()
            val existing = dao.getById(charId)
            if (existing != null && existing.syncState == SyncState.SYNCED &&
                CharacterDocumentMerger.isNoOpPatch(existing.rawJson, patchBodyJson)
            ) return@withTransaction receipt(existing)
            val now = Instant.now().toString()
            val merged = CharacterDocumentMerger.applyLocalPatch(existing?.rawJson, charId, patchBodyJson, now)
            val metadata = if (merged.metadataKeys.isNotEmpty()) {
                CharacterDocumentMerger.mergePendingMetadata(existing?.pendingMetadataJson, merged.metadataKeys)
            } else existing?.pendingMetadataJson

            dao.upsert(CharacterEntity(
                id = charId, rawJson = merged.mergedCharacterJson,
                baseServerJson = existing?.baseServerJson ?: existing?.rawJson,
                baseUpdatedAt = existing?.baseUpdatedAt,
                localUpdatedAt = now,
                hasPendingSheetPatch = existing?.hasPendingSheetPatch == true || merged.patchKind == PatchKind.SHEET,
                pendingMetadataJson = metadata,
                syncState = if (existing?.syncState == SyncState.CONFLICT) SyncState.CONFLICT else SyncState.DIRTY,
                conflictServerJson = existing?.conflictServerJson,
                conflictServerUpdatedAt = existing?.conflictServerUpdatedAt,
                sortOrder = existing?.sortOrder ?: 0
            ))
            merged.syntheticResponseJson
        }

    private fun receipt(row: CharacterEntity) = kotlinx.serialization.json.buildJsonObject {
        put("_id", JsonPrimitive(row.id))
        put("updatedAt", JsonPrimitive(row.baseUpdatedAt ?: row.localUpdatedAt))
    }.toString()

    private fun synced(id: String, raw: String, order: Int): CharacterEntity {
        require(CharacterDocumentMerger.extractId(raw) == id) { "Неверный ID персонажа" }
        val ts = CharacterDocumentMerger.extractUpdatedAt(raw)
        return CharacterEntity(id, raw, raw, ts, ts, sortOrder = order)
    }

    suspend fun recordLiveServerCharacter(
        charId: String, rawCharJson: String, session: String? = prefs.jwt,
        order: Int? = null, expected: CharacterEntity? = null
    ): String = db.withTransaction {
        check(session == prefs.jwt)
        val dao = db.characterDao()
        val current = dao.getById(charId)
        if (current != expected || (current != null && current.syncState != SyncState.SYNCED)) {
            return@withTransaction checkNotNull(current).rawJson
        }
        dao.upsert(synced(charId, rawCharJson, order ?: current?.sortOrder ?: 0))
        rawCharJson
    }

    suspend fun tryImmediateLivePatch(charId: String, jwt: String?): String? {
        // Always drain the persisted edit, including older unsent fields.
        if (jwt.isNullOrBlank() || !syncMutex.tryLock()) return null
        try {
            if (prefs.forceOfflineMode || prefs.jwt != jwt) return null
            val row = db.characterDao().getById(charId) ?: return null
            if (row.syncState == SyncState.DIRTY) flushOne(row, jwt)
            return db.characterDao().getById(charId)?.takeIf { it.syncState == SyncState.SYNCED }?.let(::receipt)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            if (e is ApiHttpException && e.statusCode == 401) prefs.authRequired = true
            return null
        } finally {
            syncMutex.unlock()
        }
    }

    suspend fun syncAll(includeSnapshot: Boolean = true): SyncResult = syncMutex.withLock {
        _isSyncing.value = true
        return@withLock try {
            withContext(Dispatchers.IO) {
                requireOnline()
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
                db.withTransaction { selectAccount(userJson, jwt) }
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
                val serverIds = listArr.map {
                    val id = (it as? JsonObject)?.get("_id") as? JsonPrimitive
                    require(id != null && id.isString && validId(id.content)) { "Некорректный список персонажей" }
                    id.content
                }
                require(serverIds.distinct().size == serverIds.size) { "Повтор ID в списке персонажей" }
                val charDao = db.characterDao()
                serverIds.forEachIndexed { index, id ->
                    val before = charDao.getById(id)
                    if (before != null && before.syncState != SyncState.SYNCED) return@forEachIndexed
                    val fullJson = api.getApi("/character/$id/", jwt)
                    recordLiveServerCharacter(id, fullJson, jwt, index, before)
                    fetchAndCacheKv("/character/$id/permissions/", jwt, required = false)
                    fetchAndCacheKv("/vortex/character/$id/groups", jwt, required = false)
                }

                if (serverIds.isEmpty()) {
                    charDao.deleteAllSynced()
                } else {
                    charDao.deleteSyncedNotIn(serverIds)
                }

                // 5. Prefetch spells and avatars
                prefetchSpellsAndAvatars(jwt, userJson, refreshDetails = includeSnapshot)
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
                requireOnline()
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

                    requireOnline()
                    require(entity.syncState == SyncState.CONFLICT) { "Конфликт уже разрешён" }
                    val owner = db.kvCacheDao().get("/auth/user/")?.rawJson?.let(CharacterDocumentMerger::extractId)
                    val copyKey = "copy:" + owner?.length + ":" + owner + ":" + charId
                    if (resolution == ConflictResolution.USE_LOCAL) {
                        val server = api.getApi("/character/$charId/", jwt)
                        pushCharacterPatches(entity, CharacterDocumentMerger.extractUpdatedAt(server), jwt)
                        db.kvCacheDao().delete(copyKey)
                    } else {
                        val copy = if (resolution == ConflictResolution.KEEP_BOTH) {
                            createCopy(entity, jwt, copyKey)
                        } else null
                        requireOnline()
                        val server = try {
                            api.getApi("/character/$charId/", jwt)
                        } catch (e: ApiHttpException) {
                            if (e.statusCode == 404 && copy != null) null else throw e
                        }
                        db.withTransaction {
                            check(dao.getById(charId) == entity) { "Лист изменился, повторите разрешение конфликта" }
                            if (copy != null) {
                                check(dao.getById(copy.id)?.syncState in setOf(null, SyncState.SYNCED)) {
                                    "Копия уже изменена на устройстве"
                                }
                                dao.upsert(copy)
                            }
                            if (server != null) dao.upsert(synced(charId, server, entity.sortOrder))
                            else dao.deleteById(charId)
                            db.kvCacheDao().delete(copyKey)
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

    private fun validId(id: String) = id.isNotEmpty() && id.all { it.isLetterOrDigit() || it == '-' || it == '_' }

    private fun requireOnline() {
        check(!prefs.forceOfflineMode) { "Отключите автономный режим для синхронизации" }
    }

    private suspend fun createCopy(entity: CharacterEntity, jwt: String, key: String): CharacterEntity {
        val sheet = CharacterDocumentMerger.buildSheetPatchBody(entity.rawJson, null)
        require("data" in json.parseToJsonElement(sheet).jsonObject) { "Нет данных для копирования" }
        val metadata = CharacterDocumentMerger.copyMetadata(entity.rawJson, entity.pendingMetadataJson)
        val remembered = db.kvCacheDao().get(key)?.rawJson
        val created = if (remembered == null) {
            try {
                api.postApi("/character/create/", "{}", jwt)
            } catch (e: java.io.IOException) {
                if (e is ApiHttpException) throw e
                error("Ответ на создание копии потерян. Перед повтором проверьте список LSS")
            }
        } else api.getApi("/character/$remembered/", jwt)
        val id = CharacterDocumentMerger.extractId(created)
        require(id != null && validId(id) && id != entity.id && (remembered == null || remembered == id)) {
            "Не удалось подтвердить ID копии"
        }
        if (remembered == null) cacheKv(key, id)
        var ts = CharacterDocumentMerger.extractUpdatedAt(created)
        for (fields in listOfNotNull(sheet, metadata)) {
            requireOnline()
            val body = CharacterDocumentMerger.buildMetadataPatchBody(fields, ts)
            ts = patchVersion(id, body, jwt)
        }
        requireOnline()
        val actual = api.getApi("/character/$id/", jwt)
        check(CharacterDocumentMerger.isNoOpPatch(actual, sheet) &&
            (metadata == null || CharacterDocumentMerger.isNoOpPatch(actual, metadata))) {
            "Копия не совпадает с локальной версией. Конфликт сохранён"
        }
        return synced(id, actual, entity.sortOrder)
    }

    private suspend fun flushDirtyInternal(jwt: String) {
        for (entity in db.characterDao().getDirty()) flushOne(entity, jwt)
    }

    private suspend fun flushOne(entity: CharacterEntity, jwt: String) {
        requireOnline()
        val path = "/character/" + entity.id + "/"
        val server = try {
            val raw = api.getApi(path, jwt)
            require(CharacterDocumentMerger.extractId(raw) == entity.id) { "Некорректный ответ LSS" }
            val ts = CharacterDocumentMerger.extractUpdatedAt(raw)
            if (entity.baseUpdatedAt == null || entity.baseUpdatedAt == ts) {
                pushCharacterPatches(entity, ts, jwt)
                return
            }
            raw
        } catch (e: ApiHttpException) {
            when (e.statusCode) {
                404 -> null
                409, 412 -> runCatching { api.getApi(path, jwt) }.getOrNull()
                else -> throw e
            }
        }
        db.withTransaction {
            val dao = db.characterDao()
            val current = dao.getById(entity.id) ?: return@withTransaction
            dao.upsert(current.copy(
                syncState = SyncState.CONFLICT, conflictServerJson = server,
                conflictServerUpdatedAt = server?.let(CharacterDocumentMerger::extractUpdatedAt)
            ))
        }
    }

    private suspend fun patchVersion(id: String, body: String, jwt: String): String {
        requireOnline()
        val path = "/character/$id/"
        val response = api.patchApi(path, body, jwt)
        require(CharacterDocumentMerger.extractId(response)?.let { it == id } != false) {
            "Сервер подтвердил другой лист"
        }
        CharacterDocumentMerger.extractUpdatedAt(response)?.let { return it }
        requireOnline()
        val server = api.getApi(path, jwt)
        check(CharacterDocumentMerger.extractId(server) == id && CharacterDocumentMerger.isNoOpPatch(server, body)) { "Сервер не подтвердил правку" }
        return checkNotNull(CharacterDocumentMerger.extractUpdatedAt(server))
    }

    private suspend fun pushCharacterPatches(entity: CharacterEntity, initial: String?, jwt: String) {
        var ts = initial
        val sheet = if (entity.hasPendingSheetPatch) {
            CharacterDocumentMerger.buildSheetPatchBody(entity.rawJson, null)
        } else null
        val parts = listOfNotNull(sheet, entity.pendingMetadataJson)
        for ((index, fields) in parts.withIndex()) {
            val body = CharacterDocumentMerger.buildMetadataPatchBody(fields, ts)
            val confirmed = patchVersion(entity.id, body, jwt)
            ts = confirmed
            // Commit each successful part separately, even if the next request fails.
            withContext(NonCancellable) {
                db.withTransaction {
                    val dao = db.characterDao()
                    val current = checkNotNull(dao.getById(entity.id))
                    val sent = json.parseToJsonElement(fields).jsonObject
                    val isSheet = index == 0 && sheet != null
                    val pendingSheet = current.hasPendingSheetPatch &&
                        !(isSheet && CharacterDocumentMerger.isNoOpPatch(current.rawJson, fields))
                    val pendingMeta = current.pendingMetadataJson?.let { raw ->
                        json.parseToJsonElement(raw).jsonObject.filter { (k, v) -> isSheet || sent[k] != v }
                            .takeIf { it.isNotEmpty() }?.let { JsonObject(it).toString() }
                    }
                    val pending = pendingSheet || pendingMeta != null
                    val base = CharacterDocumentMerger.applyLocalPatch(
                        current.baseServerJson, current.id, fields, confirmed
                    ).mergedCharacterJson
                    val local = if (pending) current.rawJson else CharacterDocumentMerger.applyLocalPatch(
                        current.rawJson, current.id, "{}", confirmed
                    ).mergedCharacterJson
                    dao.upsert(current.copy(
                        rawJson = local, baseServerJson = base, baseUpdatedAt = confirmed,
                        localUpdatedAt = if (pending) current.localUpdatedAt else confirmed,
                        hasPendingSheetPatch = pendingSheet, pendingMetadataJson = pendingMeta,
                        syncState = if (pending) SyncState.DIRTY else SyncState.SYNCED,
                        conflictServerJson = null, conflictServerUpdatedAt = null
                    ))
                }
            }
        }
    }

    private suspend fun prefetchSpellsAndAvatars(jwt: String, userJson: String, refreshDetails: Boolean) {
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

        for ((edition, slugs) in slugsByEdition) {
            for (batch in slugs.chunked(60)) {
                val joined = batch.joinToString(",")
                runCatching {
                    val raw = api.getApi("/spells/by-slug/?slugs=$joined&edition=$edition", jwt)
                    val matches = mutableListOf<SpellEntity>()
                    collectSpellsFromFlatArray(raw, edition, matches)
                    spellEntities.addAll(matches)
                    idsByEdition.getOrPut(edition) { linkedSetOf() }.addAll(matches.map { it.spellId })
                }
            }
        }

        // The interactive list has the casting stats, the description projection
        // can omit them. Cache both for browsing and preparing new spells offline.
        // Background saves only need the spells already on the sheets.
        val listIds = idsByEdition.mapValuesTo(mutableMapOf()) { it.value.toMutableSet() }
        if (refreshDetails) {
            for (row in spellEntities) {
                if (row.edition != "custom") {
                    listIds.getOrPut(row.edition) { linkedSetOf() }.add(row.spellId)
                }
            }
        }
        for ((edition, ids) in listIds) {
            for (batch in ids.filter(::validId).chunked(60)) {
                val joined = batch.joinToString(",")
                for (projection in listOf("", "&full=true&description=true")) {
                    requireOnline()
                    try {
                        val raw = api.getApiFast("/spells/list/?ids=$joined&edition=$edition$projection", jwt)
                        collectSpellsFromNestedArray(raw, edition, spellEntities)
                    } catch (e: CancellationException) {
                        throw e
                    } catch (_: java.io.IOException) {
                        // Keep previously saved fields if a batch is unavailable.
                        break
                    }
                }
            }
        }
        cacheSpells(jwt, spellEntities)

        // The list (even full=true) can contain only the description. Fetch the
        // same detail document the modal uses, just for spells on these sheets.
        val details = mutableListOf<SpellEntity>()
        for ((edition, ids) in idsByEdition) {
            for (batch in ids.filter(::validId).chunked(4)) {
                requireOnline()
                details += coroutineScope {
                    batch.map { id ->
                        async { fetchSpellDetail(id, edition, jwt, refreshDetails) }
                    }.awaitAll().filterNotNull()
                }
            }
        }
        cacheSpells(jwt, details)
        snapshotManager.ensureAvatarsCached(avatarUrls)
    }

    private suspend fun fetchSpellDetail(id: String, edition: String, jwt: String, refresh: Boolean): SpellEntity? {
        val row = db.spellDao().getByKey("$edition:$id")
        val system = row?.let { json.parseToJsonElement(it.rawJson).jsonObject["system"] as? JsonObject }
        if (!refresh && system != null &&
            listOf("activation", "range", "duration", "components").all { system[it] is JsonObject }
        ) return null

        // Mirror the modal's SRD flag for built-in spells, not user-defined ones.
        val source = system?.get("source") as? JsonObject
        val srd = if ((source?.get("book") as? JsonPrimitive)?.content == "SRD") "srd=true&" else ""
        return try {
            val raw = api.getApiFast("/spells/$id?${srd}edition=$edition", jwt)
            spellDetail(id, edition, raw)
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            null // A failed refresh must not erase a previously saved detail.
        }
    }

    private fun spellDetail(id: String, edition: String, raw: String): SpellEntity? {
        val obj = json.parseToJsonElement(raw) as? JsonObject ?: return null
        if (obj["system"] !is JsonObject) return null
        return toSpellEntity(obj, edition)?.takeIf { it.spellId == id }
    }

    suspend fun recordLiveSpell(id: String, edition: String, raw: String, jwt: String) {
        val detail = spellDetail(id, edition, raw) ?: return
        cacheSpells(jwt, listOf(detail))
    }

    private suspend fun cacheSpells(jwt: String, rows: List<SpellEntity>) {
        if (rows.isEmpty()) return
        db.withTransaction {
            if (prefs.jwt != jwt) return@withTransaction
            val dao = db.spellDao()
            val saved = rows.map { it.cacheKey }.distinct().chunked(900)
                .flatMap { dao.getByKeys(it) }.associateBy { it.cacheKey }
            val updates = mutableMapOf<String, SpellEntity>()
            for (row in rows) {
                val old = updates[row.cacheKey] ?: saved[row.cacheKey]
                updates[row.cacheKey] = if (old == null || old.rawJson == row.rawJson) row else mergeSpell(old, row)
            }
            dao.upsertAll(updates.values.filter { it != saved[it.cacheKey] })
        }
    }

    // Available spells carry classes and components, lists supply descriptions,
    // detail responses supply activation, range and duration. All share one key.
    private fun mergeSpell(old: SpellEntity, update: SpellEntity): SpellEntity {
        val base = json.parseToJsonElement(old.rawJson).jsonObject
        val next = json.parseToJsonElement(update.rawJson).jsonObject
        val fields = (base + next).toMutableMap()
        val system = base["system"] as? JsonObject
        val changes = next["system"] as? JsonObject
        if (system != null) fields["system"] = JsonObject(system + changes.orEmpty())
        return update.copy(slug = update.slug.ifBlank { old.slug }, rawJson = JsonObject(fields).toString())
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
