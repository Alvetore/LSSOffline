package app.lss.offline

import android.app.Application
import app.lss.offline.data.db.AppDatabase
import app.lss.offline.data.prefs.AppPreferences
import app.lss.offline.data.sync.LssApiClient
import app.lss.offline.data.sync.NetworkMonitor
import app.lss.offline.data.sync.SnapshotManager
import app.lss.offline.data.sync.SyncEngine
import app.lss.offline.webview.LocalApiRouter

class LssApplication : Application() {
    lateinit var database: AppDatabase
        private set
    lateinit var preferences: AppPreferences
        private set
    lateinit var apiClient: LssApiClient
        private set
    lateinit var snapshotManager: SnapshotManager
        private set
    lateinit var syncEngine: SyncEngine
        private set
    lateinit var networkMonitor: NetworkMonitor
        private set
    lateinit var localApiRouter: LocalApiRouter
        private set

    override fun onCreate() {
        super.onCreate()
        database = AppDatabase.build(this)
        preferences = AppPreferences(this)
        apiClient = LssApiClient()
        snapshotManager = SnapshotManager(this, apiClient, preferences)
        syncEngine = SyncEngine(database, apiClient, snapshotManager, preferences)
        networkMonitor = NetworkMonitor(this)
        localApiRouter = LocalApiRouter(
            appContext = this,
            db = database,
            api = apiClient,
            syncEngine = syncEngine,
            prefs = preferences,
            networkMonitor = networkMonitor
        )
    }
}
