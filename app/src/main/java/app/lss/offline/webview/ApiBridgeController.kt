package app.lss.offline.webview

import android.annotation.SuppressLint
import android.webkit.CookieManager
import android.webkit.WebView
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import app.lss.offline.data.prefs.AppPreferences
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put

class ApiBridgeController(
    private val localApiRouter: LocalApiRouter,
    private val prefs: AppPreferences,
    private val scope: CoroutineScope
) {
    private val json = Json { ignoreUnknownKeys = true }

    @SuppressLint("RequiresFeature")
    fun attach(webView: WebView, isInitiallyOffline: Boolean = false) {
        syncJwtCookieToWebView(webView)

        if (WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) {
            WebViewCompat.addWebMessageListener(
                webView,
                BRIDGE_OBJECT_NAME,
                setOf("https://longstoryshort.app")
            ) { _, message, _, _, replyProxy ->
                val raw = message.data ?: return@addWebMessageListener
                val payload = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull()
                    ?: return@addWebMessageListener
                val reqId = payload["id"]?.jsonPrimitive?.content ?: return@addWebMessageListener
                val method = payload["method"]?.jsonPrimitive?.content ?: "GET"
                val url = payload["url"]?.jsonPrimitive?.content ?: ""
                val auth = payload["authorization"]?.jsonPrimitive?.content
                val body = payload["body"]?.let { elem ->
                    if (elem is JsonObject) elem.toString() else runCatching { elem.jsonPrimitive.content }.getOrNull()
                }

                scope.launch(Dispatchers.IO) {
                    val result = try {
                        localApiRouter.handleApiCall(method, url, auth, body)
                    } catch (e: kotlinx.coroutines.CancellationException) {
                        throw e
                    } catch (_: Exception) {
                        BridgeHttpResponse(500, "Local API error", """{"statusCode":500}""")
                    }
                    val replyJson = buildJsonObject {
                        put("id", reqId)
                        put("passthrough", result.passthrough)
                        put("status", result.status)
                        put("statusText", result.statusText)
                        put("body", result.body)
                        put("contentType", result.contentType)
                    }.toString()

                    withContext(Dispatchers.Main) {
                        if (result.passthrough && prefs.jwt == null && url.startsWith("https://api.longstoryshort.app/auth/logout")) {
                            val cookies = CookieManager.getInstance()
                            cookies.setCookie("https://longstoryshort.app", "lss-jwt=; Domain=.longstoryshort.app; Path=/; Max-Age=0; Secure")
                            cookies.flush()
                        }
                        runCatching { replyProxy.postMessage(replyJson) }
                    }
                }
            }
        }

        if (WebViewFeature.isFeatureSupported(WebViewFeature.DOCUMENT_START_SCRIPT)) {
            WebViewCompat.addDocumentStartJavaScript(
                webView,
                buildDocumentStartJs(isInitiallyOffline),
                setOf("https://longstoryshort.app")
            )
        }
    }

    fun syncJwtCookieToWebView(webView: WebView) {
        if (prefs.authRequired) return
        val jwt = prefs.jwt ?: return
        val cm = CookieManager.getInstance()
        cm.setAcceptCookie(true)
        cm.setAcceptThirdPartyCookies(webView, true)
        val existing = cm.getCookie("https://longstoryshort.app").orEmpty()
        if (!existing.contains("lss-jwt=\"$jwt\"") && !existing.contains("lss-jwt=$jwt")) {
            cm.setCookie(
                "https://longstoryshort.app",
                "lss-jwt=\"$jwt\"; Domain=.longstoryshort.app; Path=/; SameSite=None; Secure"
            )
            cm.flush()
        }
    }

    companion object {
        private const val BRIDGE_OBJECT_NAME = "lssBridge"

        private fun buildDocumentStartJs(isInitiallyOffline: Boolean): String = """
            (function() {
              if (window.__lssOfflineBridgeInstalled) return;
              window.__lssOfflineBridgeInstalled = true;

              const OFFLINE_STYLE_ID = 'lss-offline-chrome-style';
              // Android WebView rounds the 5pt labels up to its minimum font size.
              // A second line in each fixed-height ability pushes skills over proficiencies.
              const SHEET_CSS = `
                .sheet_2024 .sheet-ability__modifier-score-label { white-space: nowrap; letter-spacing: normal; line-height: 1.15; }
                @media screen {
                  /* The classic sheet always renders 38 rows inside a fixed-height panel. */
                  .sheet_2024 .sheet-spells { display: flex; flex-direction: column; }
                  .sheet_2024 .sheet-spells__container { flex: 1; overflow-y: auto; }
                  .sheet_2024 .sheet-spells .sheet-table { height: calc(100% - 2.5pt); }
                  .sheet_2024 .sheet-spells .sheet-table .sheet-table__row:not(.head) .sheet-table__cell {
                    padding-block: 1.6pt;
                  }
                  .sheet_2024 .sheet-spells .sheet-table .sheet-table__cell.name {
                    min-width: 100pt;
                    max-width: 127pt;
                  }
                  .sheet_2024 .sheet-spells__container:not(.sheet-spells__container_wide-notes) .sheet-table__cell.notes {
                    min-width: 32pt;
                  }
                  .sheet_2024 .sheet-spells .sheet-table .sheet-table__cell:is(.name, .time, .range) > div {
                    white-space: normal;
                    line-height: 1.1;
                    overflow-wrap: anywhere;
                  }
                }
              `;
              const OFFLINE_CSS = 'header.nav-wrap, footer.footer { display: none !important; }';
              let desiredOfflineChrome = $isInitiallyOffline;

              window.__lssSetOfflineChrome = function(hide) {
                desiredOfflineChrome = !!hide;
                try {
                  let styleEl = document.getElementById(OFFLINE_STYLE_ID);
                  if (!styleEl) {
                    const target = document.head || document.documentElement;
                    if (target) {
                      styleEl = document.createElement('style');
                      styleEl.id = OFFLINE_STYLE_ID;
                      target.appendChild(styleEl);
                    }
                  }
                  if (styleEl) {
                    const nextText = SHEET_CSS + (desiredOfflineChrome ? OFFLINE_CSS : '');
                    if (styleEl.textContent !== nextText) {
                      styleEl.textContent = nextText;
                    }
                  }
                } catch (_) {}
              };

              window.__lssSetOfflineChrome(desiredOfflineChrome);
              if (document.addEventListener) {
                document.addEventListener('DOMContentLoaded', function() {
                  window.__lssSetOfflineChrome(desiredOfflineChrome);
                });
              }

              // Keep React Query onlineManager unpaused so local SQLite bridge reads always run offline
              try {
                const origWinAdd = window.addEventListener.bind(window);
                window.addEventListener = function(type, listener, options) {
                  if (type === 'offline') return;
                  return origWinAdd(type, listener, options);
                };
              } catch (_) {}

              if (!window.lssBridge || typeof window.fetch !== 'function') return;

              const origFetch = window.fetch.bind(window);
              const pending = new Map();
              let seq = 0;

              window.lssBridge.addEventListener('message', function(event) {
                try {
                  const msg = JSON.parse(event.data);
                  const entry = pending.get(msg.id);
                  if (!entry) return;
                  pending.delete(msg.id);
                  if (msg.passthrough) {
                    entry.resolvePassthrough();
                  } else {
                    const status = msg.status || 200;
                    const bodyText = msg.body || '';
                    const contentType = msg.contentType || 'application/json; charset=utf-8';
                    if (status === 204 || status === 304) {
                      entry.resolve(new Response(null, { status: status, statusText: msg.statusText || 'OK' }));
                    } else if (contentType.indexOf('text/event-stream') === 0 && typeof ReadableStream === 'function') {
                      let hbTimer = null;
                      const enc = new TextEncoder();
                      const sseStream = new ReadableStream({
                        start: function(controller) {
                          try {
                            controller.enqueue(enc.encode(bodyText || ': ok\n\n'));
                          } catch (_) {}
                          hbTimer = setInterval(function() {
                            try {
                              controller.enqueue(enc.encode(': ok\n\n'));
                            } catch (_) {
                              if (hbTimer !== null) {
                                clearInterval(hbTimer);
                                hbTimer = null;
                              }
                            }
                          }, 20000);
                        },
                        cancel: function() {
                          if (hbTimer !== null) {
                            clearInterval(hbTimer);
                            hbTimer = null;
                          }
                        }
                      });
                      entry.resolve(new Response(sseStream, {
                        status: status,
                        statusText: msg.statusText || 'OK',
                        headers: { 'Content-Type': contentType }
                      }));
                    } else {
                      entry.resolve(new Response(bodyText, {
                        status: status,
                        statusText: msg.statusText || 'OK',
                        headers: { 'Content-Type': contentType }
                      }));
                    }
                  }
                } catch (e) {
                  console.error('LSS bridge message error', e);
                }
              });

              function extractAuthHeader(input, init) {
                try {
                  const merged = new Headers((typeof input !== 'string' && input && input.headers) ? input.headers : undefined);
                  if (init && init.headers) {
                    const h2 = new Headers(init.headers);
                    h2.forEach(function(v, k) { merged.set(k, v); });
                  }
                  return merged.get('Authorization') || merged.get('authorization') || null;
                } catch (_) {
                  return null;
                }
              }

              window.fetch = function(input, init) {
                const rawUrl = (typeof input === 'string')
                  ? input
                  : (input && input.url) ? input.url : String(input);

                if (new URL(rawUrl, location.href).origin !== 'https://api.longstoryshort.app') {
                  return origFetch(input, init);
                }

                const method = ((init && init.method) || (typeof input !== 'string' && input && input.method) || 'GET').toUpperCase();
                const body = (init && typeof init.body === 'string') ? init.body : null;

                // Never intercept non-string multipart/FormData uploads
                if (init && init.body && typeof init.body !== 'string') {
                  return origFetch(input, init);
                }

                const authorization = extractAuthHeader(input, init);
                const id = String(++seq);

                return new Promise(function(resolve, reject) {
                  pending.set(id, {
                    resolve: resolve,
                    resolvePassthrough: function() {
                      origFetch(input, init).then(resolve, reject);
                    }
                  });
                  try {
                    window.lssBridge.postMessage(JSON.stringify({
                      id: id,
                      method: method,
                      url: rawUrl,
                      authorization: authorization,
                      body: body
                    }));
                  } catch (e) {
                    pending.delete(id);
                    origFetch(input, init).then(resolve, reject);
                  }
                });
              };
            })();
        """.trimIndent()
    }
}
