package app.lss.offline

import android.content.Context
import androidx.room.Room
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import app.lss.offline.data.db.*
import app.lss.offline.data.prefs.AppPreferences
import app.lss.offline.data.sync.*
import app.lss.offline.webview.LocalApiRouter
import kotlinx.coroutines.*
import okhttp3.mockwebserver.*
import org.junit.*
import org.junit.Assert.*
import org.junit.runner.RunWith
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.CopyOnWriteArrayList

@RunWith(AndroidJUnit4::class)
class SyncRegressionTest {
    val context = ApplicationProvider.getApplicationContext<Context>()
    val prefs = AppPreferences(context, "regression_test")
    val db = Room.inMemoryDatabaseBuilder(context, AppDatabase::class.java).build()
    val server = MockWebServer()
    val patches = CopyOnWriteArrayList<String>()
    lateinit var engine: SyncEngine
    lateinit var router: LocalApiRouter
    val inFlight = CountDownLatch(1)
    val hold = CountDownLatch(1)
    @Volatile var rejectMetadata = false
    @Volatile var malformedList = false
    @Volatile var pause = false
    @Volatile var dropCreateResponse = false
    val creates = java.util.concurrent.atomic.AtomicInteger()
    val c1 = """{"_id":"c1","updatedAt":"t1","data":"{\"hp\":25}","edition":"2014"}"""
    val sheet = """{"data":"{\"hp\":10}"}"""
    val tags = """{"tags":["a"]}"""

    @Before
    fun init() {
        prefs.jwt = "test"
        prefs.forceOfflineMode = false
        prefs.activeSnapshotHash = null
        server.dispatcher = object : okhttp3.mockwebserver.Dispatcher() {
            override fun dispatch(request: RecordedRequest): MockResponse {
                val path = request.requestUrl!!.encodedPath
                if (request.method == "PATCH") {
                    val body = request.body.readUtf8()
                    patches.add(body)
                    if (rejectMetadata && body.contains("tags")) return MockResponse().setResponseCode(503)
                    if (pause) {
                        inFlight.countDown()
                        hold.await(10, TimeUnit.SECONDS)
                    }
                    return MockResponse().setBody("""{"updatedAt":"t3"}""")
                }
                return when (path) {
                    "/auth/user/" -> MockResponse().setBody("""{"_id":"next"}""")
                    "/character/absent/" -> MockResponse().setResponseCode(404)
                    "/character/c1/" -> MockResponse().setBody(c1)
                    "/character/c2/" -> MockResponse().setBody("""{"_id":"c2","data":"{}","updatedAt":"t3"}""")
                    "/character/create/" -> if (creates.incrementAndGet() == 1 && dropCreateResponse) {
                        MockResponse().setSocketPolicy(SocketPolicy.DISCONNECT_AFTER_REQUEST)
                    } else MockResponse().setBody("""{"_id":"c2","updatedAt":"t1"}""")
                    "/character/list/" -> MockResponse().setBody(if (malformedList) """[{"id":"c1"}]""" else "[]")
                    "/page-data/app-data.json" -> MockResponse().setBody("""{"webpackCompilationHash":"review123"}""")
                    "/chunk-map.json" -> MockResponse().setBody("""{"app":["/app-1.js"]}""")
                    "/app-1.js" -> MockResponse().setResponseCode(503)
                    else -> MockResponse().setBody(if (path.startsWith("/characters/")) """<html><script src="/app-1.js"></script></html>""" else "{}")
                }
            }
        }
        server.start()
        val base = server.url("/").toString().trimEnd('/')
        val api = LssApiClient(apiBaseUrl = base, webBaseUrl = base)
        engine = SyncEngine(db, api, SnapshotManager(context, api, prefs), prefs)
        router = LocalApiRouter(context, db, api, engine, prefs, NetworkMonitor(context))
        runBlocking {engine.recordLiveServerCharacter("c1", c1)}
    }

    @After
    fun close() {
        hold.countDown()
        server.shutdown()
        db.close()
    }

    @Test
    fun missingCharacterDoesNotBlockOthers() = runBlocking {
        engine.applyLocalPatch("absent", sheet)
        engine.applyLocalPatch("c1", tags)
        assertTrue(engine.flushDirtyOnly() is SyncResult.Success)
        assertEquals(SyncState.CONFLICT, db.characterDao().getById("absent")!!.syncState)
        assertEquals(SyncState.SYNCED, db.characterDao().getById("c1")!!.syncState)
    }

    @Test
    fun partialFailureKeepsOnlyUnconfirmedMetadata() = runBlocking {
        rejectMetadata = true
        engine.applyLocalPatch("c1", sheet)
        engine.applyLocalPatch("c1", tags)
        assertTrue(engine.flushDirtyOnly() is SyncResult.Error)
        val current = db.characterDao().getById("c1")!!
        assertEquals(SyncState.DIRTY, current.syncState)
        assertFalse(current.hasPendingSheetPatch)
        assertEquals(tags, current.pendingMetadataJson)
        assertEquals("t3", current.baseUpdatedAt)
    }

    @Test
    fun livePatch() = runBlocking {
        engine.applyLocalPatch("c1", sheet)
        engine.applyLocalPatch("c1", tags)
        assertNotNull(engine.tryImmediateLivePatch("c1", prefs.jwt))
        val row = db.characterDao().getById("c1")!!
        assertEquals(SyncState.SYNCED, row.syncState)
        assertEquals(2, patches.size)
        assertTrue(patches.first().contains("data"))
        assertTrue(patches.last().contains("tags"))
        assertEquals("t3", row.baseUpdatedAt)
    }

    @Test
    fun concurrentPatch() = runBlocking {
        engine.applyLocalPatch("c1", sheet)
        pause = true
        val job = async(Dispatchers.IO) { engine.flushDirtyOnly() }
        assertTrue(inFlight.await(8, TimeUnit.SECONDS))
        engine.applyLocalPatch("c1", tags)
        assertNotNull(db.characterDao().getById("c1")!!.pendingMetadataJson)
        hold.countDown()
        val result = job.await()
        val row = db.characterDao().getById("c1")!!
        assertTrue(result is SyncResult.Success)
        assertEquals(tags, row.pendingMetadataJson)
        assertTrue(row.rawJson.contains("tags"))
    }

    private suspend fun setConflict() {
        engine.applyLocalPatch("c1", tags)
        val dao = db.characterDao()
        dao.upsert(dao.getById("c1")!!.copy(
            syncState = SyncState.CONFLICT,
            conflictServerJson = c1.replace("t1", "t2"),
            conflictServerUpdatedAt = "t2"
        ))
    }

    @Test
    fun copyMetadata() = runBlocking {
        setConflict()
        val result = engine.resolveConflict("c1", ConflictResolution.KEEP_BOTH)
        assertTrue(patches.any { it.contains("data") })
        assertTrue(result is SyncResult.Error)
        assertEquals(SyncState.CONFLICT, db.characterDao().getById("c1")!!.syncState)
        engine.resolveConflict("c1", ConflictResolution.KEEP_BOTH)
        assertEquals(1, creates.get())
    }

    @Test
    fun offline() = runBlocking {
        setConflict()
        prefs.forceOfflineMode = true
        val result = engine.resolveConflict("c1", ConflictResolution.KEEP_BOTH)
        assertEquals("forceOfflineMode result=$result", 0, server.requestCount)
    }

    @Test
    fun lostCreateResponse() = runBlocking {
        setConflict()
        dropCreateResponse = true
        val result = engine.resolveConflict("c1", ConflictResolution.KEEP_BOTH)
        assertEquals("lost response result=$result", 1, creates.get())
    }

    @Test
    fun listMissingRequiredId() = runBlocking {
        assertNotNull(db.characterDao().getById("c1"))
        malformedList = true
        val result = engine.syncAll(false)
        assertTrue(result is SyncResult.Error)
        assertNotNull("list missing _id result=$result", db.characterDao().getById("c1"))
    }

    @Test
    fun snapshot() = runBlocking {
        val base = server.url("/").toString().trimEnd('/')
        val snap = SnapshotManager(context, LssApiClient(apiBaseUrl = base, webBaseUrl = base), prefs)
        val result = runCatching {snap.ensureLatestSnapshot()}.getOrNull()
        assertNull(result)
        assertFalse(snap.getStatus().isReady)
    }

    @Test
    fun accountChange() = runBlocking {
        engine.applyLocalPatch("c1", sheet)
        db.kvCacheDao().upsert(KvCacheEntity("/auth/user/","""{"_id":"previous"}""",0))
        val auth = router.handleApiCall("GET", "https://api.longstoryshort.app/auth/user/", "Bearer new-user", null)
        assertEquals(200, auth.status)
        assertTrue(auth.body.contains("next"))
        assertEquals("new-user", prefs.jwt)
        val list = router.handleApiCall("GET", "https://api.longstoryshort.app/character/list/", "Bearer new-user", null)
        assertEquals("[]", list.body)
        assertNull(db.characterDao().getById("c1"))
        engine.changeSession("new-user", "another-token", """{"_id":"previous"}""")
        assertTrue(db.characterDao().getById("c1")!!.hasPendingSheetPatch)
        engine.changeSession("another-token", null, null)
        assertNull(prefs.jwt)
        assertTrue(db.characterDao().getAll().isEmpty())
    }
}
