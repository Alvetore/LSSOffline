pub fn build_document_start_js(is_initially_offline: bool) -> String {
    let sheet_css = serde_json::Value::String(include_str!("../../../shared/res/raw/sheet.css").into());
    let init_flag = if is_initially_offline { "true" } else { "false" };
    format!(
        r#"(function() {{
  if (window.location && window.location.origin !== 'https://longstoryshort.app') return;
  if (window.__lssOfflineBridgeInstalled) return;
  window.__lssOfflineBridgeInstalled = true;

  const OFFLINE_STYLE_ID = 'lss-offline-chrome-style';
  const SHEET_CSS = {sheet_css};
  const OFFLINE_CSS = 'header.nav-wrap, footer.footer {{ display: none !important; }}';
  let desiredOfflineChrome = {init_flag};

  window.__lssSetOfflineChrome = function(hide) {{
    desiredOfflineChrome = !!hide;
    try {{
      let styleEl = document.getElementById(OFFLINE_STYLE_ID);
      if (!styleEl) {{
        const target = document.head || document.documentElement;
        if (target) {{
          styleEl = document.createElement('style');
          styleEl.id = OFFLINE_STYLE_ID;
          target.appendChild(styleEl);
        }}
      }}
      if (styleEl) {{
        const nextText = SHEET_CSS + (desiredOfflineChrome ? OFFLINE_CSS : '');
        if (styleEl.textContent !== nextText) {{
          styleEl.textContent = nextText;
        }}
      }}
    }} catch (_) {{}}
  }};

  window.__lssSetOfflineChrome(desiredOfflineChrome);
  if (document.addEventListener) {{
    document.addEventListener('DOMContentLoaded', function() {{
      window.__lssSetOfflineChrome(desiredOfflineChrome);
    }});
  }}

  try {{
    const origWinAdd = window.addEventListener.bind(window);
    window.addEventListener = function(type, listener, options) {{
      if (type === 'offline') return;
      return origWinAdd(type, listener, options);
    }};
  }} catch (_) {{}}

  if (!window.chrome || !window.chrome.webview || typeof window.fetch !== 'function') return;

  const origFetch = window.fetch.bind(window);
  const pending = new Map();
  let seq = 0;

  window.chrome.webview.addEventListener('message', function(event) {{
    try {{
      const msg = (typeof event.data === 'string') ? JSON.parse(event.data) : event.data;
      if (!msg || !msg.id) return;
      const entry = pending.get(msg.id);
      if (!entry) return;
      pending.delete(msg.id);
      if (msg.passthrough) {{
        entry.resolvePassthrough();
      }} else {{
        const status = msg.status || 200;
        const bodyText = msg.body || '';
        const contentType = msg.contentType || 'application/json; charset=utf-8';
        if (status === 204 || status === 304) {{
          entry.resolve(new Response(null, {{ status: status, statusText: msg.statusText || 'OK' }}));
        }} else if (contentType.indexOf('text/event-stream') === 0 && typeof ReadableStream === 'function') {{
          let hbTimer = null;
          const enc = new TextEncoder();
          const sseStream = new ReadableStream({{
            start: function(controller) {{
              try {{
                controller.enqueue(enc.encode(bodyText || ': ok\n\n'));
              }} catch (_) {{}}
              hbTimer = setInterval(function() {{
                try {{
                  controller.enqueue(enc.encode(': ok\n\n'));
                }} catch (_) {{
                  if (hbTimer !== null) {{
                    clearInterval(hbTimer);
                    hbTimer = null;
                  }}
                }}
              }}, 20000);
            }},
            cancel: function() {{
              if (hbTimer !== null) {{
                clearInterval(hbTimer);
                hbTimer = null;
              }}
            }}
          }});
          entry.resolve(new Response(sseStream, {{
            status: status,
            statusText: msg.statusText || 'OK',
            headers: {{ 'Content-Type': contentType }}
          }}));
        }} else {{
          entry.resolve(new Response(bodyText, {{
            status: status,
            statusText: msg.statusText || 'OK',
            headers: {{ 'Content-Type': contentType }}
          }}));
        }}
      }}
    }} catch (e) {{
      console.error('LSS Windows bridge message error', e);
    }}
  }});

  function extractAuthHeader(input, init) {{
    try {{
      const merged = new Headers((typeof input !== 'string' && input && input.headers) ? input.headers : undefined);
      if (init && init.headers) {{
        const h2 = new Headers(init.headers);
        h2.forEach(function(v, k) {{ merged.set(k, v); }});
      }}
      return merged.get('Authorization') || merged.get('authorization') || null;
    }} catch (_) {{
      return null;
    }}
  }}

  window.fetch = function(input, init) {{
    const rawUrl = (typeof input === 'string')
      ? input
      : (input && input.url) ? input.url : String(input);

    if (new URL(rawUrl, location.href).origin !== 'https://api.longstoryshort.app') {{
      return origFetch(input, init);
    }}

    const method = ((init && init.method) || (typeof input !== 'string' && input && input.method) || 'GET').toUpperCase();
    const body = (init && typeof init.body === 'string') ? init.body : null;

    if (init && init.body && typeof init.body !== 'string') {{
      return origFetch(input, init);
    }}

    const authorization = extractAuthHeader(input, init);
    const id = String(++seq);

    return new Promise(function(resolve, reject) {{
      pending.set(id, {{
        resolve: resolve,
        resolvePassthrough: function() {{
          origFetch(input, init).then(resolve, reject);
        }}
      }});
      try {{
        window.chrome.webview.postMessage(JSON.stringify({{
          id: id,
          method: method,
          url: rawUrl,
          authorization: authorization,
          body: body
        }}));
      }} catch (e) {{
        pending.delete(id);
        origFetch(input, init).then(resolve, reject);
      }}
    }});
  }};
}})();"#
    )
}
