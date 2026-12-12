package app.lss.offline.webview

import android.graphics.Bitmap
import android.webkit.CookieManager
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import app.lss.offline.core.RouteTarget
import app.lss.offline.core.UrlRouter
import app.lss.offline.data.prefs.AppPreferences
import app.lss.offline.data.sync.NetworkMonitor
import app.lss.offline.data.sync.SnapshotManager
import java.io.ByteArrayInputStream
import java.io.FileInputStream

class OfflineWebViewClient(
    private val snapshotManager: SnapshotManager,
    private val prefs: AppPreferences,
    private val networkMonitor: NetworkMonitor,
    private val onUrlChanged: (String) -> Unit,
    private val onJwtSeenInCookies: (String) -> Unit
) : WebViewClient() {

    @Volatile
    private var useSnapshotForCurrentPage: Boolean = false

    override fun shouldInterceptRequest(
        view: WebView?,
        request: WebResourceRequest?
    ): WebResourceResponse? {
        val rawUrl = request?.url?.toString() ?: return null
        val target = UrlRouter.classify(rawUrl)

        return when (target) {
            RouteTarget.MuteTelemetryOrSw -> {
                val body = if (rawUrl.contains("/sw.js")) {
                    "// sw disabled in LSS Offline"
                } else {
                    ""
                }
                WebResourceResponse(
                    "application/javascript",
                    "UTF-8",
                    200,
                    "OK",
                    mapOf(
                        "Cache-Control" to "no-store",
                        "Access-Control-Allow-Origin" to "https://longstoryshort.app",
                        "Access-Control-Allow-Credentials" to "true",
                        "Access-Control-Allow-Methods" to "GET, POST, OPTIONS",
                        "Access-Control-Allow-Headers" to "*"
                    ),
                    ByteArrayInputStream(body.toByteArray())
                )
            }

            is RouteTarget.FrontendHtml -> {
                val isOnline = !prefs.forceOfflineMode && networkMonitor.checkCurrentlyOnline()
                val isLoginNavigation = rawUrl.contains("signin=true") ||
                    (isOnline && (prefs.jwt.isNullOrBlank() || prefs.authRequired))

                val file = snapshotManager.resolveFrontendFile(target.snapshotKey)
                if (!isLoginNavigation && file != null) {
                    useSnapshotForCurrentPage = true
                    WebResourceResponse(
                        "text/html",
                        "UTF-8",
                        200,
                        "OK",
                        mapOf("Cache-Control" to "no-cache"),
                        FileInputStream(file)
                    )
                } else {
                    useSnapshotForCurrentPage = false
                    null
                }
            }

            is RouteTarget.FrontendAsset -> {
                val isOffline = prefs.forceOfflineMode || !networkMonitor.checkCurrentlyOnline()
                if (!isOffline && !useSnapshotForCurrentPage) {
                    return null
                }
                val file = snapshotManager.resolveFrontendFile(target.relativePath)
                    ?: target.fallbackPath?.let { snapshotManager.resolveFrontendFile(it) }
                if (file != null) {
                    WebResourceResponse(
                        UrlRouter.guessMimeType(target.relativePath),
                        "UTF-8",
                        200,
                        "OK",
                        mapOf("Cache-Control" to "max-age=31536000"),
                        FileInputStream(file)
                    )
                } else if (isOffline) {
                    // Fail immediately offline (e.g. Gatsby <Link> prefetch page-data) instead of hitting network
                    WebResourceResponse(
                        UrlRouter.guessMimeType(target.relativePath),
                        "UTF-8",
                        404,
                        "Not Found",
                        mapOf("Cache-Control" to "no-store"),
                        ByteArrayInputStream(ByteArray(0))
                    )
                } else {
                    null
                }
            }

            is RouteTarget.Avatar -> {
                val file = snapshotManager.resolveAvatarFile(target.cacheKey)
                if (file != null) {
                    WebResourceResponse(
                        UrlRouter.guessMimeType(target.normalizedUrl),
                        null,
                        200,
                        "OK",
                        mapOf("Access-Control-Allow-Origin" to "*"),
                        FileInputStream(file)
                    )
                } else if (prefs.forceOfflineMode || !networkMonitor.checkCurrentlyOnline()) {
                    WebResourceResponse(
                        "text/plain",
                        "UTF-8",
                        404,
                        "Not Found",
                        emptyMap(),
                        ByteArrayInputStream(ByteArray(0))
                    )
                } else {
                    null
                }
            }

            is RouteTarget.Api -> {
                val isOffline = prefs.forceOfflineMode || !networkMonitor.checkCurrentlyOnline()
                val cleanPath = target.path.trimEnd('/')
                if (isOffline && (cleanPath.endsWith("/events") || cleanPath == "/messenger/connect")) {
                    WebResourceResponse(
                        "text/event-stream",
                        "UTF-8",
                        200,
                        "OK",
                        mapOf(
                            "Cache-Control" to "no-cache",
                            "Access-Control-Allow-Origin" to "https://longstoryshort.app"
                        ),
                        ByteArrayInputStream(": ok\n\n".toByteArray())
                    )
                } else if (isOffline) {
                    WebResourceResponse(
                        "application/json",
                        "UTF-8",
                        503,
                        "Service Unavailable",
                        mapOf("Access-Control-Allow-Origin" to "https://longstoryshort.app"),
                        ByteArrayInputStream("""{"statusCode":503,"message":"Offline"}""".toByteArray())
                    )
                } else {
                    null
                }
            }

            RouteTarget.Passthrough -> {
                if (request?.isForMainFrame == true) {
                    useSnapshotForCurrentPage = false
                }
                val isOffline = prefs.forceOfflineMode || !networkMonitor.checkCurrentlyOnline()
                if (isOffline && request?.isForMainFrame != true) {
                    WebResourceResponse(
                        "text/plain",
                        "UTF-8",
                        404,
                        "Not Found",
                        emptyMap(),
                        ByteArrayInputStream(ByteArray(0))
                    )
                } else {
                    null
                }
            }
        }
    }

    override fun onPageStarted(view: WebView?, url: String?, favicon: Bitmap?) {
        super.onPageStarted(view, url, favicon)
        if (!url.isNullOrBlank()) {
            onUrlChanged(url)
            extractCookieJwt(url)
        }
        syncOfflineChrome(view)
    }

    override fun onPageFinished(view: WebView?, url: String?) {
        super.onPageFinished(view, url)
        if (!url.isNullOrBlank()) {
            onUrlChanged(url)
            extractCookieJwt(url)
        }
        syncOfflineChrome(view)
    }

    override fun doUpdateVisitedHistory(view: WebView?, url: String?, isReload: Boolean) {
        super.doUpdateVisitedHistory(view, url, isReload)
        if (!url.isNullOrBlank()) {
            onUrlChanged(url)
        }
        syncOfflineChrome(view)
    }

    private fun syncOfflineChrome(view: WebView?) {
        val isOffline = prefs.forceOfflineMode || !networkMonitor.checkCurrentlyOnline()
        view?.evaluateJavascript(
            "window.__lssSetOfflineChrome && window.__lssSetOfflineChrome($isOffline);",
            null
        )
    }

    private fun extractCookieJwt(url: String) {
        if (!url.startsWith("https://longstoryshort.app/")) return
        val rawCookies = runCatching { CookieManager.getInstance().getCookie(url) }.getOrNull() ?: return
        val jwtCookie = rawCookies.split(';')
            .map { it.trim() }
            .firstOrNull { it.startsWith("lss-jwt=") }
            ?.substringAfter("lss-jwt=")
            ?.trim()
            ?.removePrefix("\"")
            ?.removeSuffix("\"")
        if (!jwtCookie.isNullOrBlank() && jwtCookie != "0" && jwtCookie != "null") {
            onJwtSeenInCookies(jwtCookie)
        }
    }
}
