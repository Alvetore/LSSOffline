package app.lss.offline.core

import java.net.URI

sealed class RouteTarget {
    data object MuteTelemetryOrSw : RouteTarget()
    data class Api(val path: String, val query: String?) : RouteTarget()
    data class FrontendHtml(val snapshotKey: String, val canonicalPath: String) : RouteTarget()
    data class FrontendAsset(val relativePath: String, val fallbackPath: String? = null) : RouteTarget()
    data class Avatar(val normalizedUrl: String, val cacheKey: String) : RouteTarget()
    data object Passthrough : RouteTarget()
}

object UrlRouter {
    const val WEB_HOST = "longstoryshort.app"
    const val API_HOST = "api.longstoryshort.app"
    const val AVATAR_HOST = "hotbox.longstoryshort.app"
    const val YANDEX_AVATAR_HOST = "avatars.mds.yandex.net"

    private val MUTED_HOSTS = setOf(
        "mc.yandex.ru",
        "argus.longstoryshort.app"
    )

    private val DIGITAL_PATH_REGEX = Regex("^/characters/digital/([^/]+)/?$")
    private val BUILDER_PATH_REGEX = Regex("^/characters/builder/([^/]+)/?$")
    private val DIGITAL_PAGE_DATA_REGEX = Regex("^/page-data/characters/digital/[^/]+/page-data\\.json$")
    private val BUILDER_PAGE_DATA_REGEX = Regex("^/page-data/characters/builder/[^/]+/page-data\\.json$")
    private val LEGACY_S3_AVATAR_REGEX =
        Regex("^https?://lss-s3-files\\.s3(?:\\.[a-z0-9-]+)?\\.amazonaws\\.com/(.+)$")

    fun classify(rawUrl: String): RouteTarget {
        val sanitized = rawUrl.replace("[", "%5B").replace("]", "%5D")
        val uri = runCatching { URI(sanitized) }.getOrNull() ?: return RouteTarget.Passthrough
        val host = uri.host?.lowercase() ?: return RouteTarget.Passthrough
        val path = (uri.rawPath ?: "/")
            .replace("%5B", "[", ignoreCase = true)
            .replace("%5D", "]", ignoreCase = true)

        if (host in MUTED_HOSTS) {
            return RouteTarget.MuteTelemetryOrSw
        }

        if (host == API_HOST) {
            return RouteTarget.Api(path = path, query = uri.rawQuery)
        }

        if (isAvatarHost(host, path)) {
            val normalized = normalizeAvatarUrl(rawUrl)
            return RouteTarget.Avatar(
                normalizedUrl = normalized,
                cacheKey = avatarCacheKey(normalized)
            )
        }

        if (host != WEB_HOST) {
            return RouteTarget.Passthrough
        }

        if (path == "/sw.js" || path.startsWith("/workbox-")) {
            return RouteTarget.MuteTelemetryOrSw
        }

        return when {
            path == "/characters/list" || path == "/characters/list/" ->
                RouteTarget.FrontendHtml(
                    snapshotKey = "routes/characters_list.html",
                    canonicalPath = "/characters/list/"
                )

            DIGITAL_PATH_REGEX.matches(path) ->
                RouteTarget.FrontendHtml(
                    snapshotKey = "routes/characters_digital.html",
                    canonicalPath = "/characters/digital/"
                )

            BUILDER_PATH_REGEX.matches(path) ->
                RouteTarget.FrontendHtml(
                    snapshotKey = "routes/characters_builder.html",
                    canonicalPath = "/characters/builder/"
                )

            path == "/offline-plugin-app-shell-fallback" ||
                path == "/offline-plugin-app-shell-fallback/" ||
                path == "/offline-plugin-app-shell-fallback/index.html" ->
                RouteTarget.FrontendHtml(
                    snapshotKey = "routes/offline_shell.html",
                    canonicalPath = "/offline-plugin-app-shell-fallback/index.html"
                )

            isCacheableFrontendAsset(path) -> {
                val cleanRelative = path.removePrefix("/")
                val fallback = when {
                    DIGITAL_PAGE_DATA_REGEX.matches(path) ->
                        "assets/page-data/characters/digital/[id]/page-data.json"
                    BUILDER_PAGE_DATA_REGEX.matches(path) ->
                        "assets/page-data/characters/builder/[id]/page-data.json"
                    else -> null
                }
                RouteTarget.FrontendAsset(
                    relativePath = "assets/$cleanRelative",
                    fallbackPath = fallback
                )
            }

            else -> RouteTarget.Passthrough
        }
    }

    fun isCacheableFrontendAsset(path: String): Boolean {
        if (path == "/chunk-map.json" || path == "/manifest.webmanifest") return true
        if (path.startsWith("/page-data/") && path.endsWith(".json")) return true
        if (path.startsWith("/static/") || path.startsWith("/icons/") || path.startsWith("/obr/") || path.startsWith("/fonts/")) return true
        return path.endsWith(".js") || path.endsWith(".css") ||
            path.endsWith(".woff2") || path.endsWith(".woff") || path.endsWith(".ttf") ||
            path.endsWith(".svg") || path.endsWith(".png")
    }

    private fun isAvatarHost(host: String, path: String): Boolean {
        if (host == AVATAR_HOST && path.startsWith("/avatar/")) return true
        if (host == YANDEX_AVATAR_HOST) return true
        if (host.startsWith("lss-s3-files.s3") && host.endsWith(".amazonaws.com")) return true
        return false
    }

    fun normalizeAvatarUrl(url: String): String {
        val match = LEGACY_S3_AVATAR_REGEX.matchEntire(url)
        return if (match != null) {
            "https://$AVATAR_HOST/${match.groupValues[1]}"
        } else {
            url
        }
    }

    fun avatarCacheKey(url: String): String {
        val normalized = normalizeAvatarUrl(url)
        val digest = java.security.MessageDigest.getInstance("SHA-256")
            .digest(normalized.toByteArray(Charsets.UTF_8))
        val hex = digest.joinToString("") { "%02x".format(it) }.take(24)
        val cleanPath = runCatching { URI(normalized).rawPath.orEmpty() }.getOrDefault("")
        val ext = cleanPath.substringAfterLast('.', "").lowercase()
            .takeIf { it in setOf("webp", "jpeg", "jpg", "png", "gif") } ?: "bin"
        return "$hex.$ext"
    }

    fun guessMimeType(path: String): String {
        val lower = path.substringBefore('?').lowercase()
        return when {
            lower.endsWith(".html") -> "text/html"
            lower.endsWith(".js") -> "application/javascript"
            lower.endsWith(".css") -> "text/css"
            lower.endsWith(".json") || lower.endsWith(".webmanifest") -> "application/json"
            lower.endsWith(".woff2") -> "font/woff2"
            lower.endsWith(".woff") -> "font/woff"
            lower.endsWith(".ttf") -> "font/ttf"
            lower.endsWith(".svg") -> "image/svg+xml"
            lower.endsWith(".png") -> "image/png"
            lower.endsWith(".webp") -> "image/webp"
            lower.endsWith(".jpg") || lower.endsWith(".jpeg") -> "image/jpeg"
            else -> "application/octet-stream"
        }
    }
}
