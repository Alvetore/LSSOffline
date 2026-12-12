package app.lss.offline

import android.content.Context
import androidx.room.Room
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import app.lss.offline.data.db.AppDatabase
import app.lss.offline.data.db.SyncState
import app.lss.offline.data.prefs.AppPreferences
import app.lss.offline.data.sync.ConflictResolution
import app.lss.offline.data.sync.LssApiClient
import app.lss.offline.data.sync.NetworkMonitor
import app.lss.offline.data.sync.SnapshotManager
import app.lss.offline.data.sync.SyncEngine
import app.lss.offline.data.sync.SyncResult
import app.lss.offline.webview.LocalApiRouter
import java.io.File
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class OfflineSyncEndToEndTest {
    private lateinit var context: Context
    private lateinit var server: MockWebServer
    private lateinit var prefs: AppPreferences
    private lateinit var db: AppDatabase
    private lateinit var apiClient: LssApiClient
    private lateinit var snapshotManager: SnapshotManager
    private lateinit var syncEngine: SyncEngine
    private lateinit var router: LocalApiRouter
    private val json = Json { ignoreUnknownKeys = true }

    private var serverCharUpdatedAt = "2026-12-01T10:00:00.000Z"
    private var serverCharData = """{"name":{"value":"Ольф"},"vitality":{"hp-current":{"value":65}}}"""
    private val copy = mutableMapOf<String, kotlinx.serialization.json.JsonElement>()

    private var lastServerPatchBody: String? = null
    private var serverForceConflict = false
    @Volatile private var spellDetailStatus = 200

    @Before
    fun setUp() {
        context = ApplicationProvider.getApplicationContext()
        File(context.filesDir, "snapshots").deleteRecursively()
        File(context.filesDir, "avatars").deleteRecursively()
        context.deleteDatabase("lss_offline_test.db")
        context.getSharedPreferences("lss_offline_test_prefs", Context.MODE_PRIVATE).edit().clear().commit()

        server = MockWebServer()
        server.dispatcher = object : Dispatcher() {
            override fun dispatch(request: RecordedRequest): MockResponse {
                val path = request.requestUrl?.encodedPath ?: "/"
                val query = request.requestUrl?.encodedQuery.orEmpty()
                return when {
                    path == "/page-data/app-data.json" ->
                        jsonResp("""{"webpackCompilationHash":"testhash123"}""")
                    path == "/chunk-map.json" ->
                        jsonResp("""{"app":["/app-111.js"],"component---src-pages-characters-list-tsx":["/list-111.js"],"component---src-pages-characters-digital-[id]-tsx":["/dig-111.js"],"component---src-pages-characters-builder-[id]-tsx":["/bld-111.css","/bld-111.js"]}""")
                    path == "/manifest.webmanifest" ->
                        jsonResp("""{"name":"LSS"}""")
                    path == "/characters/list/" ||
                        path == "/characters/digital/0/" ||
                        path == "/characters/builder/0/" ||
                        path == "/offline-plugin-app-shell-fallback/index.html" ->
                        MockResponse().setResponseCode(200).setBody(
                            """<html><head><link rel="stylesheet" href="/bld-111.css"></head><body><script src="/webpack-runtime-111.js"></script><script src="/app-111.js"></script></body></html>"""
                        )
                    path.startsWith("/page-data/") ->
                        jsonResp("""{"result":{},"staticQueryHashes":[]}""")
                    path == "/webpack-runtime-111.js" ->
                        MockResponse().setResponseCode(200).setBody(
                            """p.u=function(e){return({99:"dyn"}[e]?{99:"dyn"}[e]+"-":"")+{99:"999"}[e]+".js"};p.miniCssF=function(e){return""};"""
                        )
                    path == "/app-111.js" || path == "/list-111.js" || path == "/dig-111.js" ||
                        path == "/bld-111.js" || path == "/dyn-999.js" ->
                        MockResponse().setResponseCode(200).setBody("""console.log("$path");r.e(99);""")
                    path == "/bld-111.css" ->
                        MockResponse().setResponseCode(200).setBody("""body{margin:0}""")
                    path == "/auth/user/" ->
                        jsonResp("""{"_id":"u1","name":"Player"}""")
                    path == "/auth/limits/" ->
                        jsonResp("""{"characters":30,"spells":120,"datasets":5}""")
                    path == "/tag/list/" || path == "/character-dataset/list/" ||
                        path == "/messenger/list/" || path == "/spells/classes/" ||
                        path == "/spells/custom/" || path.endsWith("/groups") || path.endsWith("/events") ->
                        jsonResp("[]")
                    path.endsWith("/permissions/") ->
                        jsonResp("""{"access":"owner","users":[]}""")
                    path == "/character/list/" ->
                        jsonResp("""[${currentServerCharJson()}]""")
                    path == "/character/c1/" && request.method == "GET" ->
                        jsonResp(currentServerCharJson())
                    path == "/character/c1/" && request.method == "PATCH" -> {
                        if (serverForceConflict) {
                            return MockResponse().setResponseCode(409).setBody("""{"message":"Conflict"}""")
                        }
                        val body = request.body.readUtf8()
                        lastServerPatchBody = body
                        val obj = json.parseToJsonElement(body).jsonObject
                        obj["data"]?.jsonPrimitive?.content?.let { serverCharData = it }
                        serverCharUpdatedAt = "2026-12-01T21:00:00.000Z"
                        jsonResp("""{"_id":"c1","updatedAt":"$serverCharUpdatedAt"}""")
                    }
                    path == "/character/create/" && request.method == "POST" ->
                        jsonResp("""{"_id":"c_copy","updatedAt":"2026-12-01T21:05:00.000Z","data":"{}"}""")
                    path == "/character/c_copy/" && request.method == "PATCH" -> {
                        val fields = json.parseToJsonElement(request.body.readUtf8()).jsonObject
                        copy.putAll(fields.filterKeys { it != "clientUpdatedAt" })
                        jsonResp("""{"_id":"c_copy","updatedAt":"2026-12-01T21:06:00.000Z"}""")
                    }
                    path == "/character/c_copy/" && request.method == "GET" -> {
                        copy["_id"] = kotlinx.serialization.json.JsonPrimitive("c_copy")
                        copy["updatedAt"] = kotlinx.serialization.json.JsonPrimitive("2026-12-01T21:06:00.000Z")
                        jsonResp(kotlinx.serialization.json.JsonObject(copy).toString())
                    }
                    path == "/spells/available/" ->
                        jsonResp("""[[{"_id":"sp2","slug":"mending","classes":["wizard"],"system":{"level":0,"components":{"somatic":true}}}],[],[],[{"_id":"sp1","slug":"fireball","name":"Огненный шар","level":3,"classes":["wizard"],"system":{"source":{"book":"SRD"},"components":{"vocal":true}}}],[],[],[],[],[],[]]""")
                    path == "/spells/sp1" && query == "edition=2014" ->
                        jsonResp("""{"_id":"sp1","system":{"activation":{"type":"reaction"}}}""")
                    path == "/spells/sp1" && query == "srd=true&edition=2024" ->
                        jsonResp("""{"_id":"sp1","system":{"activation":{"type":"action"},"range":{"units":"ft","value":150},"duration":{"units":"inst"}}}""")
                            .setResponseCode(spellDetailStatus)
                    path == "/spells/list/" -> {
                        val spells = mutableListOf<String>()
                        if (query.contains("sp1") && query.contains("description=true")) {
                            spells += """{"_id":"sp1","slug":"fireball","name":"Огненный шар","system":{"description":{"value":"Вспышка"}}}"""
                        }
                        if (query.contains("sp2")) {
                            spells += if (query.contains("description=true"))
                                """{"_id":"sp2","system":{"description":{"value":"Починка"}}}"""
                            else
                                """{"_id":"sp2","system":{"activation":{"type":"minute"},"range":{"units":"touch"},"duration":{"units":"inst"}}}"""
                        }
                        jsonResp("[[${spells.joinToString(",")}]]")
                    }
                    path == "/spells/by-slug/" ->
                        jsonResp("""[{"_id":"sp1","slug":"fireball","name":"Огненный шар"}]""")
                    else -> MockResponse().setResponseCode(404)
                }
            }
        }
        server.start()

        val baseUrl = server.url("/").toString().removeSuffix("/")
        prefs = AppPreferences(context, prefsName = "lss_offline_test_prefs")
        prefs.jwt = "test-jwt-token"
        db = buildTestDb()
        apiClient = LssApiClient(apiBaseUrl = baseUrl, webBaseUrl = baseUrl)
        snapshotManager = SnapshotManager(context, apiClient, prefs)
        syncEngine = SyncEngine(db, apiClient, snapshotManager, prefs)
        router = LocalApiRouter(
            appContext = context,
            db = db,
            api = apiClient,
            syncEngine = syncEngine,
            prefs = prefs,
            networkMonitor = NetworkMonitor(context)
        )
    }

    @After
    fun tearDown() {
        db.close()
        server.shutdown()
    }

    @Test
    fun unpreparedSpellHasStatsAndDescriptionAfterFullSync() = runBlocking {
        assertTrue(syncEngine.syncAll() is SyncResult.Success)
        prefs.forceOfflineMode = true
        val response = router.handleApiCall("GET", "https://api.longstoryshort.app/spells/sp2?edition=2024", null, null)
        val system = json.parseToJsonElement(response.body).jsonObject.getValue("system").jsonObject
        assertEquals("minute", system.getValue("activation").jsonObject.getValue("type").jsonPrimitive.content)
        assertEquals("touch", system.getValue("range").jsonObject.getValue("units").jsonPrimitive.content)
        assertEquals("inst", system.getValue("duration").jsonObject.getValue("units").jsonPrimitive.content)
        assertEquals("true", system.getValue("components").jsonObject.getValue("somatic").jsonPrimitive.content)
        assertEquals("Починка", system.getValue("description").jsonObject.getValue("value").jsonPrimitive.content)
    }

    @Test
    fun cachedSpellDetailsSurviveFailedRefreshAndStayInTheirEdition() = runBlocking {
        assertTrue(syncEngine.syncAll() is SyncResult.Success)
        val url = "https://api.longstoryshort.app/spells/sp1"
        spellDetailStatus = 503
        assertTrue(syncEngine.syncAll() is SyncResult.Success)
        prefs.forceOfflineMode = true
        val system = json.parseToJsonElement(router.handleApiCall("GET", "$url?srd=true&edition=2024", null, null).body)
            .jsonObject.getValue("system").jsonObject
        assertEquals("action", system.getValue("activation").jsonObject.getValue("type").jsonPrimitive.content)
        assertEquals("150", system.getValue("range").jsonObject.getValue("value").jsonPrimitive.content)
        assertEquals("inst", system.getValue("duration").jsonObject.getValue("units").jsonPrimitive.content)
        assertEquals("true", system.getValue("components").jsonObject.getValue("vocal").jsonPrimitive.content)
        assertEquals("Вспышка", system.getValue("description").jsonObject.getValue("value").jsonPrimitive.content)
        val other = router.handleApiCall("GET", "$url?edition=2014", null, null)
        assertTrue(!other.body.contains("activation"))
        val available = router.handleApiCall("GET", "https://api.longstoryshort.app/spells/available/?classes=wizard&edition=2024", null, null)
        assertTrue(available.body.contains("fireball"))
    }

    @Test
    fun liveSpellDetailOnlyUpdatesMatchingSessionAndId() = runBlocking {
        val raw = """{"_id":"sp1","system":{"activation":{"type":"action"}}}"""
        syncEngine.recordLiveSpell("sp1", "2024", raw, "different-session")
        syncEngine.recordLiveSpell("wrong", "2024", raw, "test-jwt-token")
        assertEquals(0, db.spellDao().countAll())
        val url = "https://api.longstoryshort.app/spells/sp1"
        val live = router.handleApiCall("GET", "$url?edition=2014", null, null)
        assertTrue(live.body.contains("reaction"))
        prefs.forceOfflineMode = true
        assertEquals(live.body, router.handleApiCall("GET", "$url/?edition=2014", null, null).body)
        assertEquals("[]", router.handleApiCall("GET", "$url?edition=2024", null, null).body)
    }

    @Test
    fun fullOfflineLifecycleAndConflictKeepBoth() = runBlocking {
        // Step 2: Sync at home online
        val sync1 = syncEngine.syncAll(includeSnapshot = true)
        assertTrue(sync1 is SyncResult.Success)
        val snap = snapshotManager.getStatus()
        assertTrue(snap.isReady)
        assertNotNull(snapshotManager.resolveFrontendFile("routes/characters_digital.html"))
        assertNotNull(snapshotManager.resolveFrontendFile("routes/characters_builder.html"))
        assertNotNull(snapshotManager.resolveFrontendFile("assets/dyn-999.js"))

        // Step 3 & 4: Force offline (away from home), edit sheet locally
        prefs.forceOfflineMode = true
        val offlinePatch = """{"data":"{\"name\":{\"value\":\"Ольф\"},\"vitality\":{\"hp-current\":{\"value\":12}},\"notes\":\"Ранен в бою\"}","wizard":{"dismissed":true},"clientUpdatedAt":"2026-12-01T10:00:00.000Z"}"""
        val patchResp = router.handleApiCall("PATCH", "https://api.longstoryshort.app/character/c1/", "Bearer test-jwt-token", offlinePatch)
        assertEquals(200, patchResp.status)

        // Step 5: Kill & reopen app completely (close DB & re-instantiate everything offline)
        db.close()
        db = buildTestDb()
        syncEngine = SyncEngine(db, apiClient, snapshotManager, prefs)
        router = LocalApiRouter(context, db, apiClient, syncEngine, prefs, NetworkMonitor(context))

        val authOffline = router.handleApiCall("GET", "https://api.longstoryshort.app/auth/user/", null, null)
        assertEquals(200, authOffline.status)
        assertTrue(authOffline.body.contains("u1"))

        val charOffline = router.handleApiCall("GET", "https://api.longstoryshort.app/character/c1/", null, null)
        assertEquals(200, charOffline.status)
        assertTrue(charOffline.body.contains("Ранен в бою"))

        val listOffline = router.handleApiCall("GET", "https://api.longstoryshort.app/character/list/", null, null)
        assertEquals(200, listOffline.status)
        assertTrue(listOffline.body.contains("Ранен в бою"))

        val spellsOffline = router.handleApiCall("GET", "https://api.longstoryshort.app/spells/list/?ids=sp1&edition=2024", null, null)
        assertEquals(200, spellsOffline.status)
        val spellArr = json.parseToJsonElement(spellsOffline.body).jsonArray
        assertTrue(spellArr[0].jsonArray.isEmpty())
        assertEquals("Огненный шар", spellArr[3].jsonArray.single().jsonObject["name"]?.jsonPrimitive?.content)

        // Step 6a: Return home to Wi-Fi, server unchanged -> flush succeeds cleanly
        prefs.forceOfflineMode = false
        val syncBack = syncEngine.syncAll(includeSnapshot = false)
        assertTrue(syncBack is SyncResult.Success)
        assertEquals(0, (syncBack as SyncResult.Success).conflicts)
        assertTrue(lastServerPatchBody?.contains("Ранен в бою") == true)
        assertEquals(SyncState.SYNCED, db.characterDao().getById("c1")?.syncState)

        // Step 6b: Simulate conflict (edited offline AND modified on PC) -> KEEP_BOTH preserves both
        prefs.forceOfflineMode = true
        router.handleApiCall(
            "PATCH",
            "https://api.longstoryshort.app/character/c1/",
            "Bearer test-jwt-token",
            """{"data":"{\"name\":{\"value\":\"Ольф Телефон\"}}","wizard":{},"clientUpdatedAt":"$serverCharUpdatedAt"}"""
        )
        serverCharUpdatedAt = "2026-12-01T21:30:00.000Z" // edited on PC meanwhile
        prefs.forceOfflineMode = false

        val conflictSync = syncEngine.syncAll(includeSnapshot = false)
        assertTrue(conflictSync is SyncResult.Success)
        assertEquals(1, (conflictSync as SyncResult.Success).conflicts)
        assertEquals(SyncState.CONFLICT, db.characterDao().getById("c1")?.syncState)

        val resolved = syncEngine.resolveConflict("c1", ConflictResolution.KEEP_BOTH)
        assertTrue(resolved is SyncResult.Success)
        assertTrue(db.characterDao().getById("c_copy")!!.rawJson.contains("Ольф Телефон"))
        assertTrue(copy.containsKey("spells"))
        assertEquals(SyncState.SYNCED, db.characterDao().getById("c1")?.syncState)
    }

    private fun buildTestDb(): AppDatabase =
        Room.databaseBuilder(context, AppDatabase::class.java, "lss_offline_test.db").build()

    private fun currentServerCharJson(): String {
        val escaped = json.encodeToString(kotlinx.serialization.serializer<String>(), serverCharData)
        return """{"_id":"c1","updatedAt":"$serverCharUpdatedAt","edition":"2024","sheetEdition":"2024","access":"owner","spells":{"mode":"cards","prepared":["fireball"],"book":["fireball"],"slotless":[],"granted":[{"id":"sp1"}],"pending":[]},"wizard":{"dismissed":true},"data":$escaped}"""
    }

    private fun jsonResp(body: String): MockResponse =
        MockResponse()
            .setResponseCode(200)
            .setHeader("Content-Type", "application/json")
            .setBody(body)
}
