package app.lss.offline.data.sync

import android.util.Log
import app.lss.offline.BuildConfig
import java.io.IOException
import java.net.Inet4Address
import java.net.InetAddress
import java.net.SocketTimeoutException
import java.net.UnknownHostException
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.Dns
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody

class ApiHttpException(
    val statusCode: Int,
    val errorBody: String
) : IOException("HTTP $statusCode: $errorBody")

class ResilientDns : Dns {
    private data class CachedEntry(val addresses: List<InetAddress>, val expiresAtMs: Long)

    private val cache = ConcurrentHashMap<String, CachedEntry>()
    private val json = Json { ignoreUnknownKeys = true }
    private val dohClient by lazy {
        OkHttpClient.Builder()
            .connectTimeout(4, TimeUnit.SECONDS)
            .readTimeout(4, TimeUnit.SECONDS)
            .callTimeout(5, TimeUnit.SECONDS)
            .build()
    }

    override fun lookup(hostname: String): List<InetAddress> {
        val now = System.currentTimeMillis()
        cache[hostname]?.takeIf { it.expiresAtMs > now }?.let { return it.addresses }

        // 1. Try system DNS first, with one quick retry for transient VPN/Wi-Fi handshakes
        var lastError: UnknownHostException? = null
        for (attempt in 0..1) {
            try {
                val results = Dns.SYSTEM.lookup(hostname)
                if (results.isNotEmpty()) {
                    // Prefer IPv4 addresses first to avoid broken IPv6-only routes on some VPNs
                    val ipv4 = results.filterIsInstance<Inet4Address>()
                    val other = results.filter { it !is Inet4Address }
                    val ordered = ipv4 + other
                    cache[hostname] = CachedEntry(ordered, now + DNS_TTL_MS)
                    return ordered
                }
            } catch (e: UnknownHostException) {
                lastError = e
                if (attempt == 0) {
                    runCatching { Thread.sleep(250) }
                }
            }
        }

        // 2. Fallback via HTTPS DoH by literal IP (works even if router/VPN UDP DNS fails)
        val dohEndpoints = listOf(
            "https://1.1.1.1/dns-query?name=$hostname&type=A",
            "https://8.8.8.8/resolve?name=$hostname&type=A"
        )
        for (url in dohEndpoints) {
            val resolved = runCatching { queryDohA(url) }.getOrNull()
            if (!resolved.isNullOrEmpty()) {
                if (BuildConfig.DEBUG) {
                    Log.w("LssApi", "Resolved $hostname via DoH fallback ($url) -> ${resolved.first().hostAddress}")
                }
                cache[hostname] = CachedEntry(resolved, now + DNS_TTL_MS)
                return resolved
            }
        }

        throw lastError ?: UnknownHostException("Unable to resolve host \"$hostname\"")
    }

    private companion object {
        const val DNS_TTL_MS = 10 * 60 * 1000L
    }

    private fun queryDohA(url: String): List<InetAddress> {
        val req = Request.Builder()
            .url(url)
            .header("Accept", "application/dns-json")
            .get()
            .build()
        dohClient.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) return emptyList()
            val body = resp.body?.string().orEmpty()
            val answers = json.parseToJsonElement(body).jsonObject["Answer"]?.jsonArray ?: return emptyList()
            return answers.mapNotNull { elem ->
                val obj = elem.jsonObject
                val type = obj["type"]?.jsonPrimitive?.content?.toIntOrNull()
                val data = obj["data"]?.jsonPrimitive?.content
                if (type == 1 && !data.isNullOrBlank()) {
                    runCatching { InetAddress.getByName(data) }.getOrNull()
                } else {
                    null
                }
            }
        }
    }
}

class LssApiClient(
    val okHttpClient: OkHttpClient = defaultClient(),
    val apiBaseUrl: String = DEFAULT_API_BASE,
    val webBaseUrl: String = DEFAULT_WEB_BASE
) {
    // A disconnected response does not imply the server rejected the write.
    private val writeClient by lazy {
        okHttpClient.newBuilder().retryOnConnectionFailure(false).followRedirects(false).build()
    }

    private val interactiveClient: OkHttpClient by lazy {
        okHttpClient.newBuilder()
            .connectTimeout(3, TimeUnit.SECONDS)
            .readTimeout(5, TimeUnit.SECONDS)
            .callTimeout(6, TimeUnit.SECONDS)
            .build()
    }

    suspend fun getApi(pathWithQuery: String, jwt: String?): String =
        executeJsonRequest(
            url = "$apiBaseUrl$pathWithQuery",
            method = "GET",
            bodyJson = null,
            jwt = jwt
        )

    /**
     * Single-attempt fast GET for interactive WebView reads where Room already holds a fallback copy.
     */
    suspend fun getApiFast(pathWithQuery: String, jwt: String?): String = withContext(Dispatchers.IO) {
        val builder = Request.Builder()
            .url("$apiBaseUrl$pathWithQuery")
            .header("Accept", "application/json")
        if (!jwt.isNullOrBlank()) {
            builder.header("Authorization", "Bearer $jwt")
        }
        interactiveClient.newCall(builder.get().build()).execute().use { resp ->
            val text = resp.body?.string().orEmpty()
            if (!resp.isSuccessful) {
                throw ApiHttpException(resp.code, text.take(500))
            }
            text
        }
    }

    suspend fun patchApi(pathWithQuery: String, bodyJson: String, jwt: String): String =
        executeJsonRequest(
            url = "$apiBaseUrl$pathWithQuery",
            method = "PATCH",
            bodyJson = bodyJson,
            jwt = jwt
        )

    suspend fun postApi(pathWithQuery: String, bodyJson: String, jwt: String): String =
        executeJsonRequest(
            url = "$apiBaseUrl$pathWithQuery",
            method = "POST",
            bodyJson = bodyJson,
            jwt = jwt
        )

    suspend fun deleteApi(pathWithQuery: String, jwt: String): String =
        executeJsonRequest(
            url = "$apiBaseUrl$pathWithQuery",
            method = "DELETE",
            bodyJson = null,
            jwt = jwt
        )

    suspend fun getWebBytes(pathWithQuery: String): ByteArray = withContext(Dispatchers.IO) {
        val url = if (pathWithQuery.startsWith("http")) pathWithQuery else "$webBaseUrl$pathWithQuery"
        executeWithRetry(url) {
            val request = Request.Builder().url(url).get().build()
            okHttpClient.newCall(request).execute().use { resp ->
                val bytes = resp.body?.bytes() ?: ByteArray(0)
                if (!resp.isSuccessful) {
                    throw ApiHttpException(resp.code, bytes.toString(Charsets.UTF_8).take(300))
                }
                bytes
            }
        }
    }

    suspend fun getWebText(pathWithQuery: String): String =
        getWebBytes(pathWithQuery).toString(Charsets.UTF_8)

    suspend fun downloadBytes(fullUrl: String): ByteArray = withContext(Dispatchers.IO) {
        executeWithRetry(fullUrl) {
            val request = Request.Builder().url(fullUrl).get().build()
            okHttpClient.newCall(request).execute().use { resp ->
                val bytes = resp.body?.bytes() ?: ByteArray(0)
                if (!resp.isSuccessful) {
                    throw ApiHttpException(resp.code, "Download failed for $fullUrl")
                }
                bytes
            }
        }
    }

    private suspend fun executeJsonRequest(
        url: String,
        method: String,
        bodyJson: String?,
        jwt: String?
    ): String = withContext(Dispatchers.IO) {
        val request: () -> String = {
            val builder = Request.Builder()
                .url(url)
                .header("Accept", "application/json")
            if (!jwt.isNullOrBlank()) {
                builder.header("Authorization", "Bearer $jwt")
            }
            when (method) {
                "GET" -> builder.get()
                "DELETE" -> builder.delete()
                "PATCH" -> builder.patch((bodyJson ?: "{}").toRequestBody(JSON_MEDIA))
                "POST" -> builder.post((bodyJson ?: "{}").toRequestBody(JSON_MEDIA))
                else -> builder.method(method, bodyJson?.toRequestBody(JSON_MEDIA))
            }
            (if (method == "GET") okHttpClient else writeClient).newCall(builder.build()).execute().use { resp ->
                val text = resp.body?.string().orEmpty()
                if (!resp.isSuccessful) {
                    throw ApiHttpException(resp.code, text.take(500))
                }
                text
            }
        }
        if (method == "GET") executeWithRetry(url, request) else request()
    }

    private suspend fun <T> executeWithRetry(url: String, block: () -> T): T {
        var lastException: Exception? = null
        val delaysMs = longArrayOf(500L, 1200L)
        for (attempt in 0..delaysMs.size) {
            try {
                return block()
            } catch (e: UnknownHostException) {
                lastException = e
                if (BuildConfig.DEBUG) Log.w("LssApi", "DNS failure for $url (attempt ${attempt + 1}): ${e.message}")
            } catch (e: SocketTimeoutException) {
                lastException = e
                if (BuildConfig.DEBUG) Log.w("LssApi", "Timeout for $url (attempt ${attempt + 1}): ${e.message}")
            } catch (e: IOException) {
                if (e is ApiHttpException) throw e
                lastException = e
                if (BuildConfig.DEBUG) Log.w("LssApi", "IO error for $url (attempt ${attempt + 1}): ${e.message}")
            }
            if (attempt < delaysMs.size) {
                delay(delaysMs[attempt])
            }
        }
        throw lastException ?: IOException("Request failed for $url")
    }

    companion object {
        const val DEFAULT_API_BASE = "https://api.longstoryshort.app"
        const val DEFAULT_WEB_BASE = "https://longstoryshort.app"
        private val JSON_MEDIA = "application/json; charset=utf-8".toMediaType()

        fun defaultClient(): OkHttpClient = OkHttpClient.Builder()
            .dns(ResilientDns())
            .connectTimeout(15, TimeUnit.SECONDS)
            .readTimeout(25, TimeUnit.SECONDS)
            .writeTimeout(25, TimeUnit.SECONDS)
            .callTimeout(35, TimeUnit.SECONDS)
            .build()
    }
}
