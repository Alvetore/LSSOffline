package app.lss.offline.ui

import android.annotation.SuppressLint
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.print.PrintAttributes
import android.print.PrintManager
import android.provider.DocumentsContract
import android.view.ViewGroup
import android.webkit.CookieManager
import android.webkit.DownloadListener
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebSettings
import android.webkit.WebView
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.FileProvider
import androidx.lifecycle.lifecycleScope
import androidx.webkit.ServiceWorkerClientCompat
import androidx.webkit.ServiceWorkerControllerCompat
import androidx.webkit.WebViewFeature
import app.lss.offline.BuildConfig
import app.lss.offline.LssApplication
import app.lss.offline.core.UrlRouter
import app.lss.offline.data.sync.ConflictResolution
import app.lss.offline.webview.ApiBridgeController
import app.lss.offline.webview.OfflineWebViewClient
import java.io.File
import java.net.URLDecoder
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlinx.coroutines.launch

class MainActivity : ComponentActivity() {
    private val viewModel: MainViewModel by viewModels()
    private var webViewRef: WebView? = null
    private lateinit var bridgeController: ApiBridgeController
    private lateinit var offlineWebViewClient: OfflineWebViewClient
    private var importCallback: ValueCallback<Array<Uri>>? = null
    private val openCharacters = registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { files ->
        val callback = importCallback ?: return@registerForActivityResult
        importCallback = null
        val accepted = files.takeIf { it.isNotEmpty() && isCharacterList(webViewRef?.url) &&
            it.all { uri -> DocumentsContract.isDocumentUri(this, uri) }
        }
        callback.onReceiveValue(accepted?.toTypedArray())
    }

    private fun isCharacterList(url: String?): Boolean {
        val uri = url?.let(Uri::parse) ?: return false
        return uri.scheme == "https" && uri.encodedAuthority == UrlRouter.WEB_HOST &&
            uri.encodedPath?.trimEnd('/') == "/characters/list"
    }

    override fun onDestroy() {
        importCallback?.onReceiveValue(null)
        importCallback = null
        super.onDestroy()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(android.graphics.Color.parseColor("#181A22")),
            navigationBarStyle = SystemBarStyle.dark(android.graphics.Color.parseColor("#20222C"))
        )
        super.onCreate(savedInstanceState)
        val app = application as LssApplication

        bridgeController = ApiBridgeController(
            localApiRouter = app.localApiRouter,
            prefs = app.preferences,
            scope = lifecycleScope
        )
        offlineWebViewClient = OfflineWebViewClient(
            snapshotManager = app.snapshotManager,
            prefs = app.preferences,
            networkMonitor = app.networkMonitor,
            onUrlChanged = { url -> viewModel.onUrlChanged(url) },
            onJwtSeenInCookies = { jwt -> viewModel.onJwtCapturedFromCookies(jwt) }
        )

        app.localApiRouter.onAuthenticated = {
            runOnUiThread { viewModel.onAuthenticatedSessionActive() }
        }
        app.localApiRouter.onOfflinePdfRequested = { charId ->
            runOnUiThread { triggerOfflinePrintForCharacter(charId) }
        }

        configureServiceWorkerBlocking()

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                val wv = webViewRef
                if (wv != null && wv.canGoBack()) {
                    wv.goBack()
                } else {
                    isEnabled = false
                    onBackPressedDispatcher.onBackPressed()
                }
            }
        })

        setContent {
            MaterialTheme(
                colorScheme = darkColorScheme(
                    background = Color(0xFF1A1B26),
                    surface = Color(0xFF20222C),
                    primary = Color(0xFF4C6EF5),
                    onBackground = Color.White,
                    onSurface = Color.White
                )
            ) {
                val state by viewModel.uiState.collectAsState()
                androidx.compose.runtime.LaunchedEffect(state.isOnline) {
                    webViewRef?.let { wv ->
                        wv.settings.cacheMode = if (state.isOnline) {
                            WebSettings.LOAD_DEFAULT
                        } else {
                            WebSettings.LOAD_CACHE_ONLY
                        }
                        wv.evaluateJavascript(
                            "window.__lssSetOfflineChrome && window.__lssSetOfflineChrome(${!state.isOnline});",
                            null
                        )
                    }
                }
                MainScreen(
                    state = state,
                    onSyncClick = { viewModel.syncNow(includeSnapshot = true) },
                    onReloadClick = {
                        webViewRef?.let {
                            bridgeController.syncJwtCookieToWebView(it)
                            it.reload()
                        }
                    },
                    onGoHomeClick = {
                        webViewRef?.let {
                            bridgeController.syncJwtCookieToWebView(it)
                            it.loadUrl(MainUiState.INITIAL_URL)
                        }
                    },
                    onOpenSignInClick = {
                        webViewRef?.loadUrl("https://longstoryshort.app/characters/list/?signin=true")
                    },
                    onPrintPdfClick = { printCurrentWebView("LongStoryShort_Sheet") },
                    onToggleForceOffline = { viewModel.toggleForceOffline() },
                    onResolveConflict = { id, res -> viewModel.resolveConflict(id, res) },
                    onDismissBanner = { viewModel.clearBanner() },
                    webViewFactory = { ctx -> createConfiguredWebView(ctx, app) }
                )
            }
        }
    }

    @SuppressLint("RequiresFeature")
    private fun configureServiceWorkerBlocking() {
        if (WebViewFeature.isFeatureSupported(WebViewFeature.SERVICE_WORKER_BASIC_USAGE)) {
            runCatching {
                val swController = ServiceWorkerControllerCompat.getInstance()
                swController.setServiceWorkerClient(object : ServiceWorkerClientCompat() {
                    override fun shouldInterceptRequest(
                        request: android.webkit.WebResourceRequest
                    ): android.webkit.WebResourceResponse? =
                        offlineWebViewClient.shouldInterceptRequest(null, request)
                })
            }
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun createConfiguredWebView(context: Context, app: LssApplication): WebView {
        val webView = WebView(context).apply {
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
            setBackgroundColor(android.graphics.Color.parseColor("#20222C"))
        }

        CookieManager.getInstance().apply {
            setAcceptCookie(true)
            setAcceptThirdPartyCookies(webView, true)
        }

        val initiallyOnline = !app.preferences.forceOfflineMode && app.networkMonitor.checkCurrentlyOnline()

        webView.settings.apply {
            javaScriptEnabled = true
            domStorageEnabled = true
            allowFileAccess = false
            allowContentAccess = false
            builtInZoomControls = true
            displayZoomControls = false
            useWideViewPort = true
            loadWithOverviewMode = true
            mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
            cacheMode = if (initiallyOnline) WebSettings.LOAD_DEFAULT else WebSettings.LOAD_CACHE_ONLY
            // Remove "; wv" token so OAuth flows and modern layouts behave like mobile Chrome
            userAgentString = userAgentString.replace("; wv", "")
        }

        WebView.setWebContentsDebuggingEnabled(BuildConfig.DEBUG)

        bridgeController.attach(webView, isInitiallyOffline = !initiallyOnline)

        webView.webViewClient = offlineWebViewClient

        webView.webChromeClient = object : WebChromeClient() {
            override fun onShowFileChooser(
                view: WebView, callback: ValueCallback<Array<Uri>>, params: FileChooserParams
            ): Boolean {
                if (!isCharacterList(view.url) || importCallback != null ||
                    params.mode != FileChooserParams.MODE_OPEN_MULTIPLE
                ) return false
                importCallback = callback
                try {
                    openCharacters.launch(arrayOf("application/json"))
                } catch (_: ActivityNotFoundException) {
                    importCallback = null
                    return false
                }
                return true
            }
        }

        webView.setDownloadListener(DownloadListener { url, _, contentDisposition, mimeType, _ ->
            handleDownload(url, contentDisposition, mimeType)
        })

        webViewRef = webView
        webView.loadUrl(MainUiState.INITIAL_URL)
        return webView
    }

    private fun handleDownload(url: String, contentDisposition: String?, mimeType: String?) {
        if (url.startsWith("data:")) {
            lifecycleScope.launch {
                runCatching {
                    val commaIdx = url.indexOf(',')
                    if (commaIdx <= 0) return@runCatching
                    val meta = url.substring(5, commaIdx)
                    val encodedData = url.substring(commaIdx + 1)
                    val bytes = if (meta.contains(";base64")) {
                        android.util.Base64.decode(encodedData, android.util.Base64.DEFAULT)
                    } else {
                        URLDecoder.decode(encodedData, "UTF-8").toByteArray(Charsets.UTF_8)
                    }
                    val fileName = if (meta.contains("json")) {
                        "LSS_Character_${System.currentTimeMillis()}.json"
                    } else {
                        "LSS_Export_${System.currentTimeMillis()}"
                    }
                    shareExportedFile(fileName, mimeType ?: "application/json", bytes)
                }
            }
        } else if (url.startsWith("https://")) {
            runCatching {
                startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
            }
        }
    }

    private fun shareExportedFile(fileName: String, mimeType: String, bytes: ByteArray) {
        val dir = File(cacheDir, "exports").apply { mkdirs() }
        val file = File(dir, fileName)
        file.writeBytes(bytes)
        val uri = FileProvider.getUriForFile(this, "$packageName.fileprovider", file)
        val shareIntent = Intent(Intent.ACTION_SEND).apply {
            type = mimeType
            putExtra(Intent.EXTRA_STREAM, uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        startActivity(Intent.createChooser(shareIntent, "Сохранить или отправить файл"))
    }

    private fun triggerOfflinePrintForCharacter(charId: String) {
        val wv = webViewRef ?: return
        val current = wv.url.orEmpty()
        if (!current.contains("/characters/builder/")) {
            wv.loadUrl("https://longstoryshort.app/characters/builder/$charId/")
            wv.postDelayed({ printCurrentWebView("LSS_$charId") }, 1200)
        } else {
            printCurrentWebView("LSS_$charId")
        }
    }

    private fun printCurrentWebView(jobName: String) {
        val wv = webViewRef ?: return
        val printManager = getSystemService(Context.PRINT_SERVICE) as PrintManager
        val adapter = wv.createPrintDocumentAdapter(jobName)
        printManager.print(jobName, adapter, PrintAttributes.Builder().build())
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun MainScreen(
    state: MainUiState,
    onSyncClick: () -> Unit,
    onReloadClick: () -> Unit,
    onGoHomeClick: () -> Unit,
    onOpenSignInClick: () -> Unit,
    onPrintPdfClick: () -> Unit,
    onToggleForceOffline: () -> Unit,
    onResolveConflict: (String, ConflictResolution) -> Unit,
    onDismissBanner: () -> Unit,
    webViewFactory: (Context) -> WebView
) {
    var showOfflineDetailsSheet by remember { mutableStateOf(false) }
    var showOverflowMenu by remember { mutableStateOf(false) }
    var activeConflict by remember { mutableStateOf<ConflictCharacterUi?>(null) }

    Scaffold(
        modifier = Modifier
            .fillMaxSize()
            .background(Color(0xFF181A22))
            .navigationBarsPadding()
            .imePadding(),
        containerColor = Color(0xFF20222C),
        topBar = {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(Color(0xFF181A22))
                    .statusBarsPadding()
            ) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 10.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    val isSheetRoute = "/characters/digital/" in state.currentUrl ||
                        "/characters/builder/" in state.currentUrl
                    if (isSheetRoute) {
                        Row(
                            modifier = Modifier
                                .clip(RoundedCornerShape(16.dp))
                                .background(Color(0xFF2B3042))
                                .clickable { onGoHomeClick() }
                                .padding(horizontal = 10.dp, vertical = 6.dp),
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = "← Список",
                                color = Color.White,
                                fontSize = 12.sp,
                                fontWeight = FontWeight.Medium,
                                maxLines = 1
                            )
                        }
                        Spacer(modifier = Modifier.width(6.dp))
                    }

                    val statusColor = when {
                        state.conflicts.isNotEmpty() || state.prefs.authRequired -> Color(0xFFE03131)
                        !state.isOnline || state.dirtyCharacters > 0 -> Color(0xFFF08C00)
                        state.snapshotStatus.isReady -> Color(0xFF2F9E44)
                        else -> Color(0xFF868E96)
                    }
                    val statusText = when {
                        state.prefs.authRequired -> "Нужен вход (${state.dirtyCharacters} в очереди)"
                        state.conflicts.isNotEmpty() -> "Конфликт (${state.conflicts.size})"
                        !state.isOnline && state.dirtyCharacters > 0 -> "Оффлайн • ${state.dirtyCharacters} изм."
                        !state.isOnline -> "Оффлайн • Кэш: ${state.totalCharacters}"
                        state.dirtyCharacters > 0 -> "Выгрузка: ${state.dirtyCharacters}"
                        state.snapshotStatus.isReady -> "Готово к оффлайну (${state.totalCharacters})"
                        else -> "Онлайн • Нажмите Синхр."
                    }

                    Row(
                        modifier = Modifier
                            .weight(1f)
                            .clip(RoundedCornerShape(16.dp))
                            .background(Color(0xFF252836))
                            .clickable {
                                if (state.conflicts.isNotEmpty()) {
                                    activeConflict = state.conflicts.first()
                                } else {
                                    showOfflineDetailsSheet = true
                                }
                            }
                            .padding(horizontal = 10.dp, vertical = 6.dp),
                        verticalAlignment = Alignment.CenterVertically
                    ) {
                        Box(
                            modifier = Modifier
                                .size(9.dp)
                                .clip(CircleShape)
                                .background(statusColor)
                        )
                        Spacer(modifier = Modifier.width(8.dp))
                        Text(
                            text = statusText,
                            color = Color.White,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Medium,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis
                        )
                    }

                    Spacer(modifier = Modifier.width(8.dp))

                    OutlinedButton(
                        onClick = if (state.prefs.authRequired) onOpenSignInClick else onSyncClick,
                        enabled = !state.isSyncing,
                        modifier = Modifier.height(34.dp),
                        contentPadding = androidx.compose.foundation.layout.PaddingValues(
                            horizontal = 10.dp,
                            vertical = 0.dp
                        )
                    ) {
                        if (state.isSyncing) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(14.dp),
                                strokeWidth = 2.dp
                            )
                            Spacer(modifier = Modifier.width(6.dp))
                            Text("Синк...", fontSize = 12.sp)
                        } else {
                            Text(
                                text = if (state.prefs.authRequired) "Войти" else "Синхр.",
                                fontSize = 12.sp
                            )
                        }
                    }

                    Box {
                        TextButton(
                            onClick = { showOverflowMenu = true },
                            modifier = Modifier.height(34.dp),
                            contentPadding = androidx.compose.foundation.layout.PaddingValues(horizontal = 8.dp)
                        ) {
                            Text("⋮", color = Color.White, fontSize = 18.sp, fontWeight = FontWeight.Bold)
                        }
                        DropdownMenu(
                            expanded = showOverflowMenu,
                            onDismissRequest = { showOverflowMenu = false }
                        ) {
                            DropdownMenuItem(
                                text = { Text("Список персонажей") },
                                onClick = {
                                    showOverflowMenu = false
                                    onGoHomeClick()
                                }
                            )
                            DropdownMenuItem(
                                text = { Text("Обновить страницу") },
                                onClick = {
                                    showOverflowMenu = false
                                    onReloadClick()
                                }
                            )
                            DropdownMenuItem(
                                text = { Text("Печать / Сохранить PDF") },
                                onClick = {
                                    showOverflowMenu = false
                                    onPrintPdfClick()
                                }
                            )
                            DropdownMenuItem(
                                text = { Text("Статус оффлайн-кэша") },
                                onClick = {
                                    showOverflowMenu = false
                                    showOfflineDetailsSheet = true
                                }
                            )
                            DropdownMenuItem(
                                text = {
                                    Text(
                                        if (state.prefs.forceOfflineMode) "Выйти из автономного режима"
                                        else "Автономный режим"
                                    )
                                },
                                onClick = {
                                    showOverflowMenu = false
                                    onToggleForceOffline()
                                }
                            )
                        }
                    }
                }

                if (state.isSyncing) {
                    LinearProgressIndicator(modifier = Modifier.fillMaxWidth().height(2.dp))
                }

                val bannerText = state.statusBannerMessage
                if (!bannerText.isNullOrBlank()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(Color(0xFF2B3042))
                            .padding(horizontal = 12.dp, vertical = 6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween
                    ) {
                        Text(
                            text = bannerText,
                            color = Color(0xFFE9ECEF),
                            fontSize = 12.sp,
                            modifier = Modifier.weight(1f)
                        )
                        Text(
                            text = "✕",
                            color = Color(0xFFADB5BD),
                            fontSize = 14.sp,
                            modifier = Modifier
                                .clickable { onDismissBanner() }
                                .padding(start = 12.dp)
                        )
                    }
                }
            }
        }
    ) { innerPadding ->
        Box(
            modifier = Modifier
                .fillMaxSize()
                .padding(innerPadding)
        ) {
            AndroidView(
                factory = webViewFactory,
                modifier = Modifier.fillMaxSize()
            )
        }
    }

    if (showOfflineDetailsSheet) {
        ModalBottomSheet(onDismissRequest = { showOfflineDetailsSheet = false }) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 20.dp, vertical = 8.dp)
            ) {
                Text(
                    "Готовность к игре без интернета",
                    fontSize = 18.sp,
                    fontWeight = FontWeight.Bold
                )
                Spacer(modifier = Modifier.height(12.dp))
                StatusLine(
                    "Оба вида листа (Интерактивный + Классический)",
                    if (state.snapshotStatus.isReady) "Кэш готов (${state.snapshotStatus.assetCount} файлов)"
                    else "Не загружен"
                )
                StatusLine("Персонажей в локальной БД", "${state.totalCharacters}")
                StatusLine("Заклинаний в локальной БД", "${state.spellsCount}")
                StatusLine("Ожидают выгрузки на LSS", "${state.dirtyCharacters}")
                StatusLine("Конфликтов", "${state.conflicts.size}")
                StatusLine(
                    "Последний полный синк",
                    if (state.prefs.lastFullSyncAtMs > 0L) {
                        SimpleDateFormat("dd.MM.yyyy HH:mm", Locale.getDefault())
                            .format(Date(state.prefs.lastFullSyncAtMs))
                    } else "Ещё не выполнялся"
                )
                HorizontalDivider(modifier = Modifier.padding(vertical = 10.dp))
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("Автономный режим", fontWeight = FontWeight.Medium)
                        Text(
                            "Работать без интернета внутри приложения — изменения сохраняются локально до синхронизации.",
                            fontSize = 12.sp,
                            color = Color(0xFFADB5BD)
                        )
                    }
                    Switch(
                        checked = state.prefs.forceOfflineMode,
                        onCheckedChange = { onToggleForceOffline() }
                    )
                }
                Spacer(modifier = Modifier.height(14.dp))
                Button(
                    onClick = {
                        showOfflineDetailsSheet = false
                        onSyncClick()
                    },
                    modifier = Modifier.fillMaxWidth()
                ) {
                    Text("Синхронизировать всё сейчас")
                }
                Spacer(modifier = Modifier.height(16.dp))
            }
        }
    }

    activeConflict?.let { conflict ->
        AlertDialog(
            onDismissRequest = { activeConflict = null },
            title = { Text("Конфликт синхронизации: ${conflict.name}") },
            text = {
                Text(
                    "Персонаж был изменён как оффлайн на устройстве, так и на сервере LSS. Выберите, какую версию сохранить:"
                )
            },
            confirmButton = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(
                        onClick = {
                            val id = conflict.id
                            activeConflict = null
                            onResolveConflict(id, ConflictResolution.KEEP_BOTH)
                        },
                        modifier = Modifier.fillMaxWidth()
                    ) {
                        Text("Сохранить обе (копией в LSS)")
                    }
                    OutlinedButton(
                        onClick = {
                            val id = conflict.id
                            activeConflict = null
                            onResolveConflict(id, ConflictResolution.USE_LOCAL)
                        },
                        modifier = Modifier.fillMaxWidth()
                    ) {
                        Text("Перезаписать версией с телефона")
                    }
                    OutlinedButton(
                        onClick = {
                            val id = conflict.id
                            activeConflict = null
                            onResolveConflict(id, ConflictResolution.USE_SERVER)
                        },
                        colors = ButtonDefaults.outlinedButtonColors(contentColor = Color(0xFFFF6B6B)),
                        modifier = Modifier.fillMaxWidth()
                    ) {
                        Text("Загрузить с сервера (отменить правки)")
                    }
                }
            },
            dismissButton = {
                TextButton(onClick = { activeConflict = null }) {
                    Text("Позже")
                }
            }
        )
    }
}

@Composable
private fun StatusLine(label: String, value: String) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(vertical = 4.dp),
        horizontalArrangement = Arrangement.SpaceBetween
    ) {
        Text(label, fontSize = 13.sp, color = Color(0xFFCED4DA), modifier = Modifier.weight(1f))
        Text(value, fontSize = 13.sp, fontWeight = FontWeight.SemiBold, color = Color.White)
    }
}
