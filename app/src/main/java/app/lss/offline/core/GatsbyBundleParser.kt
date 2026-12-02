package app.lss.offline.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive

data class WebpackChunkMaps(
    val jsNameMap: Map<String, String>,
    val jsHashMap: Map<String, String>,
    val cssNameMap: Map<String, String>,
    val cssHashMap: Map<String, String>,
    val jsFallbackToId: Boolean = false,
    val cssFallbackToId: Boolean = false
) {
    fun resolveJsChunk(chunkId: String): String? {
        val hash = jsHashMap[chunkId] ?: return null
        val name = jsNameMap[chunkId] ?: if (jsFallbackToId) chunkId else null
        return if (!name.isNullOrBlank()) "/$name-$hash.js" else "/$hash.js"
    }

    fun resolveCssChunk(chunkId: String): String? {
        val hash = cssHashMap[chunkId] ?: return null
        val name = cssNameMap[chunkId] ?: if (cssFallbackToId) chunkId else null
        return if (!name.isNullOrBlank()) "/$name.$hash.css" else "/$hash.css"
    }
}

object GatsbyBundleParser {
    private val json = Json { ignoreUnknownKeys = true }

    private val HTML_ASSET_ATTR_REGEX =
        Regex("""(?:src|href)\s*=\s*["']([^"']+)["']""", RegexOption.IGNORE_CASE)
    private val STATIC_ASSET_REGEX =
        Regex("""["'](/(?:static|icons|obr|fonts)/[a-zA-Z0-9._/\-]+\.(?:woff2|woff|ttf|eot|png|jpg|jpeg|webp|svg))["']""")
    private val STATIC_CSS_URL_REGEX =
        Regex("""url\(["']?(/(?:static|icons|obr|fonts)/[a-zA-Z0-9._/\-]+\.(?:woff2|woff|ttf|eot|png|jpg|jpeg|webp|svg))["']?\)""")
    private val DYNAMIC_E_CALL_REGEX =
        Regex("""\.e\((\d+)\)""")
    private val KEY_VALUE_PAIR_REGEX =
        Regex("""(?:(\d+)|"([^"]+)")\s*:\s*"([^"]+)"""")

    private val TARGET_CHUNK_MAP_KEYS = setOf(
        "app",
        "component---src-pages-characters-list-tsx",
        "component---src-pages-characters-digital-[id]-tsx",
        "component---src-pages-characters-digital-tsx",
        "component---src-pages-characters-builder-[id]-tsx",
        "component---src-pages-characters-builder-tsx",
        "component---cache-caches-gatsby-plugin-offline-app-shell-js"
    )

    fun extractHtmlAssetPaths(html: String): Set<String> {
        val out = linkedSetOf<String>()
        for (match in HTML_ASSET_ATTR_REGEX.findAll(html)) {
            val raw = match.groupValues[1].trim()
            val path = normalizeLocalPath(raw) ?: continue
            if (UrlRouter.isCacheableFrontendAsset(path)) {
                out.add(path)
            }
        }
        return out
    }

    fun extractChunkMapPaths(chunkMapJson: String): Set<String> {
        val out = linkedSetOf<String>()
        val root = runCatching { json.parseToJsonElement(chunkMapJson).jsonObject }.getOrNull()
            ?: return out
        for ((key, value) in root) {
            if (key in TARGET_CHUNK_MAP_KEYS && value is JsonArray) {
                for (elem in value) {
                    val path = normalizeLocalPath(elem.jsonPrimitive.content) ?: continue
                    out.add(path)
                }
            }
        }
        return out
    }

    fun extractPageDataAssets(pageDataJson: String): Set<String> {
        val out = linkedSetOf<String>()
        val root = runCatching { json.parseToJsonElement(pageDataJson).jsonObject }.getOrNull()
            ?: return out
        val hashes = root["staticQueryHashes"] as? JsonArray ?: return out
        for (elem in hashes) {
            val hash = runCatching { elem.jsonPrimitive.content }.getOrNull()?.trim().orEmpty()
            if (hash.isNotEmpty()) {
                out.add("/page-data/sq/d/$hash.json")
            }
        }
        return out
    }

    fun parseWebpackRuntime(runtimeJs: String): WebpackChunkMaps {
        val puBody = extractFunctionBody(runtimeJs, ".u=function(")
            ?: extractFunctionBody(runtimeJs, ".u=(")
            ?: ""
        val cssBody = extractFunctionBody(runtimeJs, ".miniCssF=function(")
            ?: extractFunctionBody(runtimeJs, ".miniCssF=(")
            ?: ""

        val jsMaps = extractObjectLiterals(puBody)
        val cssMaps = extractObjectLiterals(cssBody)

        val (jsName, jsHash) = when {
            jsMaps.size >= 2 -> jsMaps.first() to jsMaps.last()
            jsMaps.size == 1 -> emptyMap<String, String>() to jsMaps[0]
            else -> emptyMap<String, String>() to emptyMap()
        }
        val (cssName, cssHash) = when {
            cssMaps.size >= 2 -> cssMaps.first() to cssMaps.last()
            cssMaps.size == 1 -> emptyMap<String, String>() to cssMaps[0]
            else -> emptyMap<String, String>() to emptyMap()
        }

        return WebpackChunkMaps(
            jsNameMap = jsName,
            jsHashMap = jsHash,
            cssNameMap = cssName,
            cssHashMap = cssHash,
            jsFallbackToId = puBody.contains("||e)"),
            cssFallbackToId = cssBody.contains("||e)")
        )
    }

    fun extractDynamicChunkIds(jsCode: String): Set<String> {
        val out = linkedSetOf<String>()
        for (match in DYNAMIC_E_CALL_REGEX.findAll(jsCode)) {
            out.add(match.groupValues[1])
        }
        return out
    }

    fun extractStaticAssetPaths(codeOrCss: String): Set<String> {
        val out = linkedSetOf<String>()
        for (match in STATIC_ASSET_REGEX.findAll(codeOrCss)) {
            out.add(match.groupValues[1])
        }
        for (match in STATIC_CSS_URL_REGEX.findAll(codeOrCss)) {
            out.add(match.groupValues[1])
        }
        return out
    }

    fun isCharacterRelevantScript(path: String): Boolean {
        val file = path.substringAfterLast('/')
        if (!file.endsWith(".js")) return false
        if (file.startsWith("webpack-runtime-") || file.startsWith("framework-")) return false
        if (file.startsWith("component---") &&
            !file.startsWith("component---src-pages-characters-") &&
            !file.startsWith("component---cache-caches-gatsby-plugin-offline")
        ) {
            return false
        }
        return true
    }

    private fun extractFunctionBody(source: String, marker: String): String? {
        val idx = source.indexOf(marker)
        if (idx < 0) return null
        val braceStart = source.indexOf('{', idx)
        if (braceStart < 0) return null
        var depth = 0
        var inString: Char? = null
        var escaped = false
        for (i in braceStart until source.length) {
            val ch = source[i]
            if (inString != null) {
                if (escaped) {
                    escaped = false
                } else if (ch == '\\') {
                    escaped = true
                } else if (ch == inString) {
                    inString = null
                }
                continue
            }
            when (ch) {
                '"', '\'' -> inString = ch
                '{' -> depth++
                '}' -> {
                    depth--
                    if (depth == 0) {
                        return source.substring(braceStart, i + 1)
                    }
                }
            }
        }
        return null
    }

    private fun extractObjectLiterals(fnBody: String): List<Map<String, String>> {
        val maps = mutableListOf<Map<String, String>>()
        var i = 1 // skip outer '{'
        while (i < fnBody.length) {
            if (fnBody[i] == '{') {
                val end = findMatchingBrace(fnBody, i) ?: break
                val literal = fnBody.substring(i + 1, end)
                val parsed = linkedMapOf<String, String>()
                for (pair in KEY_VALUE_PAIR_REGEX.findAll(literal)) {
                    val key = pair.groupValues[1].ifEmpty { pair.groupValues[2] }
                    val value = pair.groupValues[3]
                    parsed[key] = value
                }
                if (parsed.isNotEmpty()) {
                    maps.add(parsed)
                }
                i = end + 1
            } else {
                i++
            }
        }
        return maps
    }

    private fun findMatchingBrace(text: String, start: Int): Int? {
        var depth = 0
        var inString: Char? = null
        var escaped = false
        for (i in start until text.length) {
            val ch = text[i]
            if (inString != null) {
                if (escaped) {
                    escaped = false
                } else if (ch == '\\') {
                    escaped = true
                } else if (ch == inString) {
                    inString = null
                }
                continue
            }
            when (ch) {
                '"', '\'' -> inString = ch
                '{' -> depth++
                '}' -> {
                    depth--
                    if (depth == 0) return i
                }
            }
        }
        return null
    }

    private fun normalizeLocalPath(raw: String): String? {
        val withoutQuery = raw.substringBefore('?').substringBefore('#')
        return when {
            withoutQuery.startsWith("https://longstoryshort.app/") ->
                withoutQuery.removePrefix("https://longstoryshort.app")
            withoutQuery.startsWith("/") && !withoutQuery.startsWith("//") ->
                withoutQuery
            else -> null
        }
    }
}
