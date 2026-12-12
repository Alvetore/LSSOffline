package app.lss.offline.data.sync

import android.content.Context
import android.util.Log
import app.lss.offline.BuildConfig
import app.lss.offline.core.GatsbyBundleParser
import app.lss.offline.core.UrlRouter
import app.lss.offline.data.prefs.AppPreferences
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive

data class SnapshotStatus(
    val hash: String?,
    val assetCount: Int,
    val isReady: Boolean
)

class SnapshotManager(
    context: Context,
    private val api: LssApiClient,
    private val prefs: AppPreferences
) {
    private val json = Json { ignoreUnknownKeys = true }
    private val snapshotsRoot = File(context.filesDir, "snapshots").apply { mkdirs() }
    private val avatarsRoot = File(context.filesDir, "avatars").apply { mkdirs() }

    fun getStatus(): SnapshotStatus {
        val hash = prefs.activeSnapshotHash ?: return SnapshotStatus(null, 0, false)
        val dir = snapshotDir(hash)
        if (!isSnapshotValid(dir)) return SnapshotStatus(hash, 0, false)
        val assetsDir = File(dir, "assets")
        val count = assetsDir.walkTopDown().count { it.isFile } +
            File(dir, "routes").listFiles().orEmpty().count { it.isFile }
        return SnapshotStatus(hash = hash, assetCount = count, isReady = true)
    }

    fun resolveFrontendFile(relativeKey: String): File? {
        val hash = prefs.activeSnapshotHash ?: return null
        val file = File(snapshotDir(hash), relativeKey)
        return file.takeIf { it.exists() && it.isFile && it.length() > 0L }
    }

    fun resolveAvatarFile(cacheKey: String): File? {
        val file = File(avatarsRoot, cacheKey)
        return file.takeIf { it.exists() && it.isFile && it.length() > 0L }
    }

    suspend fun ensureAvatarsCached(urls: Set<String>) = withContext(Dispatchers.IO) {
        if (urls.isEmpty()) return@withContext
        val sem = Semaphore(4)
        coroutineScope {
            urls.map { rawUrl ->
                async {
                    sem.withPermit {
                        val normalized = UrlRouter.normalizeAvatarUrl(rawUrl)
                        val key = UrlRouter.avatarCacheKey(normalized)
                        val target = File(avatarsRoot, key)
                        if (target.exists() && target.length() > 0L) return@withPermit
                        runCatching {
                            val bytes = api.downloadBytes(normalized)
                            if (bytes.isNotEmpty()) {
                                val tmp = File(avatarsRoot, "$key.tmp")
                                tmp.writeBytes(bytes)
                                tmp.renameTo(target)
                            }
                        }
                    }
                }
            }.awaitAll()
        }
    }

    suspend fun ensureLatestSnapshot(force: Boolean = false): SnapshotStatus =
        withContext(Dispatchers.IO) {
            if (BuildConfig.DEBUG) Log.i("LssSnapshot", "Checking app-data.json...")
            val appDataRaw = api.getWebText("/page-data/app-data.json")
            val hash = json.parseToJsonElement(appDataRaw)
                .jsonObject["webpackCompilationHash"]
                ?.jsonPrimitive
                ?.content
                ?.takeIf { it.isNotBlank() }
                ?: error("Missing webpackCompilationHash in app-data.json")

            val activeHash = prefs.activeSnapshotHash
            val activeDir = snapshotDir(hash)
            if (!force && activeHash == hash && File(activeDir, SNAPSHOT_MARKER).exists() && isSnapshotValid(activeDir)) {
                if (BuildConfig.DEBUG) Log.i("LssSnapshot", "Snapshot $hash already active and valid")
                return@withContext getStatus()
            }
            if (BuildConfig.DEBUG) Log.i("LssSnapshot", "Downloading new snapshot $hash...")

            val stagingDir = File(snapshotsRoot, "staging_$hash")
            if (stagingDir.exists()) stagingDir.deleteRecursively()
            File(stagingDir, "routes").mkdirs()
            File(stagingDir, "assets").mkdirs()

            // 1. Download core HTML shells and Gatsby metadata
            val routeFiles = mapOf(
                "/characters/list/" to "routes/characters_list.html",
                "/characters/digital/0/" to "routes/characters_digital.html",
                "/characters/builder/0/" to "routes/characters_builder.html",
                "/offline-plugin-app-shell-fallback/index.html" to "routes/offline_shell.html"
            )
            val htmlContents = mutableListOf<String>()
            for ((webPath, localKey) in routeFiles) {
                val bytes = api.getWebBytes(webPath)
                File(stagingDir, localKey).writeBytes(bytes)
                htmlContents.add(bytes.toString(Charsets.UTF_8))
            }

            writeAsset(stagingDir, "/page-data/app-data.json", appDataRaw.toByteArray(Charsets.UTF_8))
            val chunkMapRaw = api.getWebText("/chunk-map.json")
            writeAsset(stagingDir, "/chunk-map.json", chunkMapRaw.toByteArray(Charsets.UTF_8))

            runCatching {
                writeAsset(stagingDir, "/manifest.webmanifest", api.getWebBytes("/manifest.webmanifest"))
            }

            val pageDataPaths = listOf(
                "/page-data/characters/list/page-data.json",
                "/page-data/characters/digital/[id]/page-data.json",
                "/page-data/characters/builder/[id]/page-data.json",
                "/page-data/offline-plugin-app-shell-fallback/page-data.json"
            )
            val discoveredPaths = linkedSetOf<String>()
            for (pdPath in pageDataPaths) {
                val pdRaw = api.getWebText(pdPath)
                writeAsset(stagingDir, pdPath, pdRaw.toByteArray(Charsets.UTF_8))
                discoveredPaths.addAll(GatsbyBundleParser.extractPageDataAssets(pdRaw))
            }

            // 2. Gather initial asset closure from HTML + chunk-map + standard PWA icons
            htmlContents.forEach { html ->
                discoveredPaths.addAll(GatsbyBundleParser.extractHtmlAssetPaths(html))
                discoveredPaths.addAll(GatsbyBundleParser.extractStaticAssetPaths(html))
            }
            discoveredPaths.addAll(GatsbyBundleParser.extractChunkMapPaths(chunkMapRaw))
            for (size in listOf(48, 72, 96, 144, 192, 256, 384, 512)) {
                discoveredPaths.add("/icons/icon-${size}x${size}.png")
            }

            // 3. Fetch webpack-runtime first so we can resolve dynamic .e(<id>) imports
            val runtimePath = discoveredPaths.firstOrNull {
                it.substringAfterLast('/').startsWith("webpack-runtime-") && it.endsWith(".js")
            }
            var chunkMaps = GatsbyBundleParser.parseWebpackRuntime("")
            if (runtimePath != null) {
                val runtimeBytes = api.getWebBytes(runtimePath)
                writeAsset(stagingDir, runtimePath, runtimeBytes)
                chunkMaps = GatsbyBundleParser.parseWebpackRuntime(runtimeBytes.toString(Charsets.UTF_8))
            }

            // 4. Download closure breadth-first (up to 4 passes for dynamic imports + fonts)
            val downloaded = hashSetOf<String>()
            runtimePath?.let { downloaded.add(it) }
            val sem = Semaphore(6)

            var frontier = discoveredPaths.filter { it !in downloaded }.toSet()
            var pass = 0
            while (frontier.isNotEmpty() && pass < 4) {
                pass++
                val nextFrontier = linkedSetOf<String>()
                val fetchedBatch = coroutineScope {
                    frontier.map { assetPath ->
                        async {
                            sem.withPermit {
                                val result = runCatching {
                                    val bytes = api.getWebBytes(assetPath)
                                    writeAsset(stagingDir, assetPath, bytes)
                                    assetPath to bytes
                                }.getOrNull()
                                result
                            }
                        }
                    }.awaitAll().filterNotNull()
                }
                downloaded.addAll(frontier)

                for ((assetPath, bytes) in fetchedBatch) {
                    val isJs = assetPath.endsWith(".js")
                    val isCss = assetPath.endsWith(".css")
                    val isPageData = assetPath.endsWith(".json") && assetPath.startsWith("/page-data/")
                    if (isJs && GatsbyBundleParser.isCharacterRelevantScript(assetPath)) {
                        val text = bytes.toString(Charsets.UTF_8)
                        for (chunkId in GatsbyBundleParser.extractDynamicChunkIds(text)) {
                            chunkMaps.resolveJsChunk(chunkId)?.let { nextFrontier.add(it) }
                            chunkMaps.resolveCssChunk(chunkId)?.let { nextFrontier.add(it) }
                        }
                        nextFrontier.addAll(GatsbyBundleParser.extractStaticAssetPaths(text))
                    } else if (isCss) {
                        val text = bytes.toString(Charsets.UTF_8)
                        nextFrontier.addAll(GatsbyBundleParser.extractStaticAssetPaths(text))
                    } else if (isPageData) {
                        val text = bytes.toString(Charsets.UTF_8)
                        nextFrontier.addAll(GatsbyBundleParser.extractPageDataAssets(text))
                    }
                }
                frontier = nextFrontier.filter { it !in downloaded }.toSet()
            }

            val requiredAssets = downloaded.filter { it.endsWith(".js") || it.endsWith(".css") }
            check(requiredAssets.any { it.endsWith(".js") }) { "В сборке отсутствуют скрипты" }
            File(stagingDir, SNAPSHOT_MARKER).writeText(requiredAssets.joinToString("\n"))
            check(isSnapshotComplete(stagingDir)) {
                "Downloaded Gatsby snapshot is incomplete for hash $hash"
            }

            val finalDir = snapshotDir(hash)
            if (finalDir.exists()) finalDir.deleteRecursively()
            check(stagingDir.renameTo(finalDir)) { "Failed to promote snapshot $hash" }

            prefs.activeSnapshotHash = hash

            // Clean up obsolete snapshots
            snapshotsRoot.listFiles().orEmpty()
                .filter { it.isDirectory && it.name != finalDir.name }
                .forEach { it.deleteRecursively() }

            getStatus()
        }

    private fun writeAsset(rootDir: File, webPath: String, bytes: ByteArray) {
        val rel = webPath.removePrefix("/")
        val target = File(rootDir, "assets/$rel")
        target.parentFile?.mkdirs()
        target.writeBytes(bytes)
    }

    private fun snapshotDir(hash: String): File = File(snapshotsRoot, "snapshot_$hash")

    private fun isSnapshotValid(dir: File): Boolean =
        isSnapshotComplete(dir)

    private fun isSnapshotComplete(dir: File): Boolean {
        if (!dir.exists() || !dir.isDirectory) return false
        val required = listOf(
            "routes/characters_list.html",
            "routes/characters_digital.html",
            "routes/characters_builder.html",
            "assets/page-data/app-data.json",
            "assets/page-data/characters/list/page-data.json",
            "assets/page-data/characters/digital/[id]/page-data.json",
            "assets/page-data/characters/builder/[id]/page-data.json"
        )
        val assets = runCatching { File(dir, SNAPSHOT_MARKER).readLines() }.getOrNull() ?: return false
        if (assets.none { it.endsWith(".js") }) return false
        return (required + assets.map { "assets/" + it.removePrefix("/") }).all { rel ->
            val f = File(dir, rel)
            f.isFile && f.length() > 0L
        }
    }

    private companion object {
        const val SNAPSHOT_MARKER = ".snapshot_v3"
    }
}
