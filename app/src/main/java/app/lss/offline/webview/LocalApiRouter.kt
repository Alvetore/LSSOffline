package app.lss.offline.webview

import android.content.Context
import androidx.room.withTransaction
import kotlinx.coroutines.CancellationException
import app.lss.offline.core.CachedSpellRecord
import app.lss.offline.core.CharacterDocumentMerger
import app.lss.offline.core.SpellQueryResolver
import app.lss.offline.data.db.AppDatabase
import app.lss.offline.data.db.KvCacheEntity
import app.lss.offline.data.db.SyncState
import app.lss.offline.data.prefs.AppPreferences
import app.lss.offline.data.sync.ApiHttpException
import app.lss.offline.data.sync.LssApiClient
import app.lss.offline.data.sync.NetworkMonitor
import app.lss.offline.data.sync.SyncEngine
import app.lss.offline.data.sync.SyncWorker
import java.net.URI
import kotlinx.serialization.json.Json

data class BridgeHttpResponse(
    val status: Int = 200,
    val statusText: String = "OK",
    val body: String = "",
    val passthrough: Boolean = false,
    val contentType: String = "application/json; charset=utf-8"
)

class LocalApiRouter(
    private val appContext: Context,
    private val db: AppDatabase,
    private val api: LssApiClient,
    private val syncEngine: SyncEngine,
    private val prefs: AppPreferences,
    private val networkMonitor: NetworkMonitor,
    var onAuthenticated: (() -> Unit)? = null,
    var onOfflinePdfRequested: ((String) -> Unit)? = null
) {
    private val json = Json { ignoreUnknownKeys = true }

    private val characterDetailRegex = Regex("^/character/([^/]+)/?$")
    private val characterPermRegex = Regex("^/character/([^/]+)/permissions/?$")
    private val characterLinkAccessRegex = Regex("^/character/([^/]+)/link-access/?$")
    private val vortexGroupsRegex = Regex("^/vortex/character/([^/]+)/groups/?$")
    private val sheetEventsRegex = Regex("^/character-api/v1/sheets/([^/]+)/events/?$")
    private val pdfRegex = Regex("^/v2/character/([^/]+)/pdf/?$")

    suspend fun handleApiCall(
        method: String,
        rawUrl: String,
        authorizationHeader: String?,
        body: String?
    ): BridgeHttpResponse {
        val uri = runCatching { URI(rawUrl.replace("[", "%5B").replace("]", "%5D")) }.getOrNull()
        if (uri == null || uri.scheme != "https" || uri.host != "api.longstoryshort.app" ||
            uri.port !in setOf(-1, 443) || uri.userInfo != null) return BridgeHttpResponse(passthrough = true)
        val jwtFromHeader = authorizationHeader
            ?.takeIf { it.startsWith("Bearer ", ignoreCase = true) }
            ?.substring(7)
            ?.trim()
            ?.takeIf { it.isNotBlank() && it != "null" && it != "undefined" }

        val session = prefs.jwt
        val jwt = jwtFromHeader ?: session
        val online = !prefs.forceOfflineMode && networkMonitor.checkCurrentlyOnline()
        val path = uri.rawPath.orEmpty()
        if (path.startsWith("/auth/logout")) {
            if (!online) return offlineUnavailable()
            syncEngine.changeSession(session, null, null)
            return BridgeHttpResponse(passthrough = true)
        }
        if (path.trimEnd('/') == "/auth/user") {
            val result = handleAuthUser(jwt, online, session)
            return if (jwt == prefs.jwt) result else unauthorized()
        }
        if (jwt != prefs.jwt) return unauthorized()
        if (jwt == null && !path.startsWith("/auth/") && !path.startsWith("/v2/auth/")) {
            return if (online) BridgeHttpResponse(passthrough = true) else unauthorized()
        }
        val result = route(method, uri, body, jwt, online)
        return if (prefs.jwt == jwt) result else unauthorized()
    }

    private fun unauthorized() = BridgeHttpResponse(401, "Unauthorized", """{"statusCode":401}""")

    private suspend fun route(
        method: String, uri: URI, body: String?, activeJwt: String?, isOnline: Boolean
    ): BridgeHttpResponse {
        val path = uri.rawPath ?: "/"
        val query = uri.rawQuery
        val pathWithQuery = if (query.isNullOrBlank()) path else "$path?$query"

        // Always pass through auth login/registration/password/avatar-upload flows when online
        if (path.startsWith("/auth/login") ||
            path.startsWith("/v2/auth/login") ||
            path.startsWith("/auth/register") ||
            path.startsWith("/auth/password") ||
            path.startsWith("/auth/verify-email") ||
            path.startsWith("/auth/email") ||
            path.startsWith("/auth/bind") ||
            path.startsWith("/files/avatar")
        ) {
            return if (isOnline) {
                BridgeHttpResponse(passthrough = true)
            } else {
                offlineUnavailable("Операция авторизации недоступна без интернета")
            }
        }

        // PDF download: pass through online, trigger Android PrintManager offline
        pdfRegex.matchEntire(path)?.let { match ->
            return if (isOnline) {
                BridgeHttpResponse(passthrough = true)
            } else {
                val charId = match.groupValues[1]
                onOfflinePdfRequested?.invoke(charId)
                BridgeHttpResponse(
                    status = 200,
                    body = "",
                    passthrough = false
                )
            }
        }

        // Character list
        if (path == "/character/list/" || path == "/character/list") {
            return handleCharacterList(activeJwt, isOnline)
        }

        // Character detail GET / PATCH
        characterDetailRegex.matchEntire(path)?.let { match ->
            val charId = match.groupValues[1]
            if (charId !in setOf("list", "create", "party", "multi")) {
                return when (method) {
                    "GET" -> handleCharacterGet(charId, activeJwt, isOnline)
                    "PATCH" -> handleCharacterPatch(charId, body ?: "{}", activeJwt, isOnline)
                    else -> if (isOnline) BridgeHttpResponse(passthrough = true) else offlineUnavailable()
                }
            }
        }

        // Link access PATCH or other mutations online-only
        if (characterLinkAccessRegex.matches(path) ||
            path == "/character/create/" ||
            path == "/v2/character/create/" ||
            path == "/character/party/" ||
            path.startsWith("/character/multi") ||
            method == "POST" ||
            method == "DELETE"
        ) {
            return if (isOnline) {
                BridgeHttpResponse(passthrough = true)
            } else {
                offlineUnavailable("Создание и удаление недоступны без интернета")
            }
        }

        // Spells endpoints
        if (path.startsWith("/spells/")) {
            return handleSpells(path, pathWithQuery, query, activeJwt, isOnline)
        }

        // SSE stream for live sheet/room/messenger events: pass through online, keep-alive SSE offline
        if (sheetEventsRegex.matches(path) ||
            path.trimEnd('/').endsWith("/events") ||
            path.trimEnd('/') == "/messenger/connect"
        ) {
            return if (isOnline) {
                BridgeHttpResponse(passthrough = true)
            } else {
                BridgeHttpResponse(
                    status = 200,
                    statusText = "OK",
                    body = ": ok\n\n",
                    contentType = "text/event-stream; charset=utf-8"
                )
            }
        }

        // Auxiliary read endpoints with KV cache + safe offline fallbacks
        if (method == "GET") {
            val defaultFallback = when {
                path == "/auth/limits/" -> """{"characters":30,"spells":120,"datasets":5}"""
                path == "/auth/tier/" -> """{"tier":"free"}"""
                path == "/tag/list/" ||
                    path == "/character-dataset/list/" ||
                    path == "/messenger/list/" ||
                    vortexGroupsRegex.matches(path) -> "[]"
                characterPermRegex.matches(path) -> """{"access":"owner","users":[]}"""
                else -> null
            }

            if (defaultFallback != null) {
                return handleCachedGet(pathWithQuery, activeJwt, isOnline, defaultFallback)
            }
        }

        return if (isOnline) {
            BridgeHttpResponse(passthrough = true)
        } else {
            val cached = db.kvCacheDao().get(pathWithQuery)
            if (cached != null) {
                BridgeHttpResponse(200, "OK", cached.rawJson)
            } else {
                offlineUnavailable()
            }
        }
    }

    private suspend fun handleAuthUser(activeJwt: String?, isOnline: Boolean, session: String?): BridgeHttpResponse {
        if (activeJwt != session) {
            if (!isOnline || activeJwt == null) return unauthorized()
            return try {
                val live = api.getApi("/auth/user/", activeJwt)
                syncEngine.changeSession(session, activeJwt, live)
                onAuthenticated?.invoke()
                BridgeHttpResponse(body = live)
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                unauthorized()
            }
        }
        if (session == null) return unauthorized()
        val cachedUser = db.kvCacheDao().get("/auth/user/")?.rawJson
        val hasDirty = db.characterDao().getDirty().isNotEmpty() ||
            db.characterDao().getConflicts().isNotEmpty()

        if (!isOnline) {
            return if (cachedUser != null) {
                BridgeHttpResponse(200, "OK", cachedUser)
            } else {
                BridgeHttpResponse(401, "Unauthorized", """{"statusCode":401,"message":"Unauthorized"}""")
            }
        }

        return try {
            val live = if (cachedUser != null) {
                api.getApiFast("/auth/user/", activeJwt)
            } else {
                api.getApi("/auth/user/", activeJwt)
            }
            syncEngine.changeSession(session, activeJwt, live)
            onAuthenticated?.invoke()
            BridgeHttpResponse(200, "OK", live)
        } catch (e: ApiHttpException) {
            if (session != prefs.jwt) return unauthorized()
            if (e.statusCode == 401 && cachedUser != null && hasDirty) {
                prefs.authRequired = true
                BridgeHttpResponse(200, "OK", cachedUser)
            } else {
                if (e.statusCode == 401) prefs.authRequired = true
                BridgeHttpResponse(e.statusCode, "Error", e.errorBody)
            }
        } catch (_: Exception) {
            if (session != prefs.jwt) return unauthorized()
            if (cachedUser != null) {
                BridgeHttpResponse(200, "OK", cachedUser)
            } else {
                offlineUnavailable()
            }
        }
    }

    private suspend fun handleCharacterList(activeJwt: String?, isOnline: Boolean): BridgeHttpResponse {
        val localChars = db.characterDao().getAll()
        val hasLocalModifications = localChars.any { it.syncState != SyncState.SYNCED }

        if (!isOnline || hasLocalModifications) {
            if (localChars.isNotEmpty()) {
                val rebuilt = CharacterDocumentMerger.rebuildCharacterListJson(localChars.map { it.rawJson })
                return BridgeHttpResponse(200, "OK", rebuilt)
            }
            if (!isOnline) {
                return BridgeHttpResponse(200, "OK", "[]")
            }
        }

        if (activeJwt.isNullOrBlank()) {
            return BridgeHttpResponse(401, "Unauthorized", """{"statusCode":401,"message":"Unauthorized"}""")
        }

        return try {
            val liveList = if (localChars.isNotEmpty()) {
                api.getApiFast("/character/list/", activeJwt)
            } else {
                api.getApi("/character/list/", activeJwt)
            }
            BridgeHttpResponse(200, "OK", liveList)
        } catch (e: ApiHttpException) {
            if (e.statusCode == 401 && localChars.isNotEmpty()) {
                prefs.authRequired = true
                val rebuilt = CharacterDocumentMerger.rebuildCharacterListJson(localChars.map { it.rawJson })
                BridgeHttpResponse(200, "OK", rebuilt)
            } else {
                BridgeHttpResponse(e.statusCode, "Error", e.errorBody)
            }
        } catch (_: Exception) {
            val rebuilt = CharacterDocumentMerger.rebuildCharacterListJson(localChars.map { it.rawJson })
            BridgeHttpResponse(200, "OK", rebuilt)
        }
    }

    private suspend fun handleCharacterGet(
        charId: String,
        activeJwt: String?,
        isOnline: Boolean
    ): BridgeHttpResponse {
        val existing = db.characterDao().getById(charId)
        if (existing != null && existing.syncState != SyncState.SYNCED) {
            return BridgeHttpResponse(200, "OK", existing.rawJson)
        }

        if (!isOnline) {
            return if (existing != null) {
                BridgeHttpResponse(200, "OK", existing.rawJson)
            } else {
                BridgeHttpResponse(404, "Not Found", """{"statusCode":404,"message":"Персонаж не закэширован оффлайн"}""")
            }
        }

        if (activeJwt.isNullOrBlank()) {
            return if (existing != null) {
                BridgeHttpResponse(200, "OK", existing.rawJson)
            } else {
                BridgeHttpResponse(401, "Unauthorized", """{"statusCode":401,"message":"Unauthorized"}""")
            }
        }

        return try {
            val live = if (existing != null) {
                api.getApiFast("/character/$charId/", activeJwt)
            } else {
                api.getApi("/character/$charId/", activeJwt)
            }
            BridgeHttpResponse(body = syncEngine.recordLiveServerCharacter(charId, live, activeJwt, expected = existing))
        } catch (e: ApiHttpException) {
            if (existing != null && e.statusCode == 401) {
                prefs.authRequired = true
                BridgeHttpResponse(200, "OK", existing.rawJson)
            } else {
                BridgeHttpResponse(e.statusCode, "Error", e.errorBody)
            }
        } catch (_: Exception) {
            if (existing != null) {
                BridgeHttpResponse(200, "OK", existing.rawJson)
            } else {
                offlineUnavailable()
            }
        }
    }

    private suspend fun handleCharacterPatch(
        charId: String,
        body: String,
        activeJwt: String?,
        isOnline: Boolean
    ): BridgeHttpResponse {
        val syntheticResp = try {
            syncEngine.applyLocalPatch(charId, body, activeJwt)
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            return BridgeHttpResponse(500, "Save failed", """{"message":"Не удалось сохранить правку"}""")
        }

        if (isOnline && !activeJwt.isNullOrBlank()) {
            val liveResp = syncEngine.tryImmediateLivePatch(charId, activeJwt)
            if (liveResp != null) {
                return BridgeHttpResponse(200, "OK", liveResp)
            }
        }

        SyncWorker.enqueueWhenOnline(appContext)
        return BridgeHttpResponse(200, "OK", syntheticResp)
    }

    private val spellDetailRegex = Regex("^/spells/([^/]+)/?$")

    private suspend fun handleSpells(
        path: String,
        pathWithQuery: String,
        query: String?,
        activeJwt: String?,
        isOnline: Boolean
    ): BridgeHttpResponse {
        val params = SpellQueryResolver.parseQueryParams(query)
        val edition = params["edition"]?.takeIf { it == "2014" || it == "2024" } ?: "2024"
        val detailId = spellDetailRegex.matchEntire(path)?.groupValues?.get(1)
            ?.takeUnless { it in setOf("list", "by-slug", "available", "custom", "classes") }
        if (isOnline && !activeJwt.isNullOrBlank()) {
            try {
                val live = api.getApi(pathWithQuery, activeJwt)
                if (detailId != null) {
                    syncEngine.recordLiveSpell(detailId, edition, live, activeJwt)
                } else if (path == "/spells/custom/" || path == "/spells/classes/") {
                    cacheForSession(activeJwt, pathWithQuery, live)
                }
                return BridgeHttpResponse(200, "OK", live)
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                // Fall back to local spell resolver
            }
        }

        return when {
            path == "/spells/list/" || path == "/spells/list" -> {
                val spells = db.spellDao().getAll().map {
                    CachedSpellRecord(it.spellId, it.slug, it.edition, it.rawJson)
                }
                val body = SpellQueryResolver.buildSpellListResponse(params["ids"], edition, spells)
                BridgeHttpResponse(200, "OK", body)
            }

            path == "/spells/by-slug/" || path == "/spells/by-slug" -> {
                val spells = db.spellDao().getAll().map {
                    CachedSpellRecord(it.spellId, it.slug, it.edition, it.rawJson)
                }
                val body = SpellQueryResolver.buildSpellsBySlugResponse(params["slugs"], edition, spells)
                BridgeHttpResponse(200, "OK", body)
            }

            path == "/spells/available/" || path == "/spells/available" -> {
                val spells = db.spellDao().getAll().map {
                    CachedSpellRecord(it.spellId, it.slug, it.edition, it.rawJson)
                }
                val body = SpellQueryResolver.buildAvailableSpellsResponse(params["classes"], edition, spells)
                BridgeHttpResponse(200, "OK", body)
            }

            path == "/spells/custom/" || path == "/spells/custom" -> {
                val cached = db.kvCacheDao().get("/spells/custom/")?.rawJson ?: "[]"
                BridgeHttpResponse(200, "OK", cached)
            }

            path == "/spells/classes/" || path == "/spells/classes" -> {
                val cached = db.kvCacheDao().get(pathWithQuery)?.rawJson
                    ?: db.kvCacheDao().get("/spells/classes/")?.rawJson
                    ?: "[]"
                BridgeHttpResponse(200, "OK", cached)
            }

            else -> {
                if (detailId != null) {
                    val dao = db.spellDao()
                    val found = dao.getByKey("$edition:$detailId") ?: dao.getByKey("custom:$detailId")
                    if (found != null) return BridgeHttpResponse(body = found.rawJson)
                }
                BridgeHttpResponse(200, "OK", "[]")
            }
        }
    }

    private suspend fun handleCachedGet(
        pathWithQuery: String,
        activeJwt: String?,
        isOnline: Boolean,
        fallbackJson: String
    ): BridgeHttpResponse {
        val cached = db.kvCacheDao().get(pathWithQuery)?.rawJson
        if (!isOnline || activeJwt.isNullOrBlank()) {
            return BridgeHttpResponse(200, "OK", cached ?: fallbackJson)
        }
        return try {
            val live = if (cached != null) {
                api.getApiFast(pathWithQuery, activeJwt)
            } else {
                api.getApi(pathWithQuery, activeJwt)
            }
            cacheForSession(activeJwt, pathWithQuery, live)
            BridgeHttpResponse(200, "OK", live)
        } catch (_: Exception) {
            BridgeHttpResponse(200, "OK", cached ?: fallbackJson)
        }
    }

    private suspend fun cacheForSession(token: String, key: String, raw: String) = db.withTransaction {
        if (prefs.jwt == token) db.kvCacheDao().upsert(KvCacheEntity(key, raw, System.currentTimeMillis()))
    }

    private fun offlineUnavailable(message: String = "Недоступно без интернета"): BridgeHttpResponse =
        BridgeHttpResponse(
            status = 503,
            statusText = "Service Unavailable",
            body = """{"statusCode":503,"message":${json.encodeToString(kotlinx.serialization.serializer<String>(), message)}}"""
        )
}
