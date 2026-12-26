package com.tofu.client.ui

import android.Manifest
import android.annotation.SuppressLint
import android.content.ClipData
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.net.http.SslError
import android.os.Build
import android.os.Environment
import android.os.Message
import android.provider.MediaStore
import android.util.Base64
import android.util.Log
import android.webkit.ConsoleMessage
import android.webkit.CookieManager
import android.webkit.PermissionRequest
import android.webkit.SslErrorHandler
import android.webkit.URLUtil
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.FileProvider
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.BugReport
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.OpenInBrowser
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.TextButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SmallFloatingActionButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.platform.LocalLifecycleOwner
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.window.Dialog
import com.tofu.client.session.TrustedWebBridge
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import com.tofu.client.clientDiagnostics
import com.tofu.client.session.ClientReport
import com.tofu.client.BuildConfig
import com.tofu.client.R
import com.tofu.client.data.Profile
import com.tofu.client.data.AuthType
import com.tofu.client.session.InteractiveSso
import com.tofu.client.session.ServerUrl
import kotlinx.coroutines.Job
import com.tofu.client.session.DiagLog
import com.tofu.client.session.LocalKernelCookie
import com.tofu.client.session.LoginResult
import com.tofu.client.session.ReauthWebViewClient
import com.tofu.client.session.SessionManager
import com.tofu.client.ui.theme.TofuButtonShape
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.io.OutputStream
import java.net.URLDecoder

/**
 * Hosts the Tofu SPA in a WebView for one active [profile].
 *
 * [ReauthWebViewClient] handles session-expiry re-auth (silent re-login on a
 * redirect-to-login / 401) and renderer-death recovery (returns to the profile
 * list instead of stranding a dead blank WebView). JS console output and load
 * errors are mirrored to logcat (remote-debuggable via chrome://inspect) — the
 * on-screen diagnostic overlay used during the blank-screen investigation has
 * been removed now that the viewport-height root cause is fixed server-side.
 *
 * A small floating Refresh button provides the reload affordance a WebView
 * shell otherwise lacks (unlike Chrome, there is no address bar / menu). It
 * replaces the removed pull-to-refresh, which was unusable here: the SPA keeps
 * html/body overflow:hidden and scrolls an INNER div, so SwipeRefreshLayout's
 * scrollY-based "am I at the top?" check always read 0 and every pull-down
 * reloaded mid-chat. A button is always available regardless of the SPA's inner
 * scroll position and hijacks no touch gesture.
 *
 * Voice input: the SPA's mic button calls getUserMedia(). A WebView denies that
 * by default, so [WebChromeClient.onPermissionRequest] must explicitly grant the
 * web-origin audio capture — AND the app must hold the runtime RECORD_AUDIO
 * permission (dangerous, so requested on first use via micLauncher). The
 * manifest permission alone is insufficient for either gate.
 */
/** Open [uri] in the system browser / handler app. */
private fun openExternal(ctx: Context, uri: Uri) {
    try {
        ctx.startActivity(Intent(Intent.ACTION_VIEW, uri))
    } catch (e: Exception) {
        ctx.clientDiagnostics()?.exception("ExternalBrowser", e)
        Log.w("TofuWebScreen", "no handler: ${e.javaClass.simpleName}")
        Toast.makeText(ctx, ctx.getString(R.string.web_no_app), Toast.LENGTH_SHORT).show()
    }
}

/** Pending SAF download payload for API 26–28 (avoids WRITE_EXTERNAL_STORAGE / DownloadManager). */
private sealed interface PendingSafDownload {
    val fileName: String
    val mimeType: String
    data class Http(override val fileName: String, override val mimeType: String, val url: String) : PendingSafDownload
    data class Bytes(override val fileName: String, override val mimeType: String, val bytes: ByteArray) : PendingSafDownload
}

private fun decodeDataUrl(dataUrl: String): Pair<String, ByteArray>? {
    if (!dataUrl.startsWith("data:", ignoreCase = true)) return null
    val comma = dataUrl.indexOf(',')
    if (comma < 5) return null
    val meta = dataUrl.substring(5, comma)
    val payload = dataUrl.substring(comma + 1)
    val parts = meta.split(';')
    val mime = parts.firstOrNull()?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
    val isBase64 = parts.drop(1).any { it.equals("base64", ignoreCase = true) }
    val bytes = try {
        if (isBase64) Base64.decode(payload, Base64.DEFAULT)
        else URLDecoder.decode(payload, "UTF-8").toByteArray(Charsets.UTF_8)
    } catch (_: Exception) {
        return null
    }
    return mime to bytes
}

private suspend fun writeToMediaStoreDownloads(
    ctx: Context,
    fileName: String,
    mimeType: String,
    writer: suspend (OutputStream) -> Unit,
) {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
        throw IOException("MediaStore.Downloads requires API 29+")
    }
    val resolver = ctx.contentResolver
    val values = ContentValues().apply {
        put(MediaStore.MediaColumns.DISPLAY_NAME, fileName)
        put(MediaStore.MediaColumns.MIME_TYPE, mimeType)
        put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
        put(MediaStore.MediaColumns.IS_PENDING, 1)
    }
    val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
        ?: throw IOException("Could not create download entry")
    try {
        val stream = resolver.openOutputStream(uri) ?: throw IOException("Could not open download stream")
        stream.use { out -> writer(out) }
        val done = ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }
        resolver.update(uri, done, null, null)
    } catch (e: Exception) {
        runCatching { resolver.delete(uri, null, null) }
        throw e
    }
}

private fun buildChooserWithCamera(
    ctx: Context,
    picker: Intent,
    pendingCameraUri: Array<Uri?>,
    pendingCameraFile: Array<File?>,
): Intent? {
    pendingCameraFile[0]?.let { runCatching { it.delete() } }
    pendingCameraFile[0] = null
    val photoFile = try {
        File.createTempFile("tofu_capture_", ".jpg", ctx.cacheDir)
    } catch (e: Exception) {
        ctx.clientDiagnostics()?.exception("CameraCapture", e)
        Log.w("TofuFileChooser", "cannot stage capture file: ${e.javaClass.simpleName}")
        return null
    }
    val uri = try {
        FileProvider.getUriForFile(ctx, "${ctx.packageName}.fileprovider", photoFile)
    } catch (e: Exception) {
        runCatching { photoFile.delete() }
        ctx.clientDiagnostics()?.exception("FileProvider", e)
        Log.w("TofuFileChooser", "FileProvider unavailable: ${e.javaClass.simpleName}")
        return null
    }
    val capture = Intent(MediaStore.ACTION_IMAGE_CAPTURE)
        .putExtra(MediaStore.EXTRA_OUTPUT, uri)
        .addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_READ_URI_PERMISSION)
    // Choosers propagate grants via ClipData, not intent flags, on many OEMs.
    capture.clipData = ClipData.newUri(ctx.contentResolver, "capture", uri)
    pendingCameraUri[0] = uri
    pendingCameraFile[0] = photoFile
    return Intent.createChooser(picker, null).putExtra(
        Intent.EXTRA_INITIAL_INTENTS, arrayOf(capture),
    )
}

/** Map a WebView console level to the single-letter level the report uses. */
private fun consoleLevelLetter(level: ConsoleMessage.MessageLevel): String =
    when (level) {
        ConsoleMessage.MessageLevel.ERROR -> "E"
        ConsoleMessage.MessageLevel.WARNING -> "W"
        ConsoleMessage.MessageLevel.DEBUG -> "D"
        else -> "I"
    }

/**
 * Fire the web diagnostics collector. Its async result is delivered through
 * the injected `TofuDiag.deliver(...)` bridge into [WebScreen]'s pending state
 * (NOT copied directly), so the "Report a problem" sheet can merge it into the
 * report payload. If the collector is missing (old web build) or errors, the
 * bridge still receives an explanatory object, so the sheet reports something
 * useful rather than a silent gap.
 */
private fun collectWebDiagnostics(wv: WebView?) {
    if (wv == null) return
    val js = """
        (function(){
          if (typeof window.TofuDiag === 'undefined' || !window.TofuDiag || typeof window.TofuDiag.deliver !== 'function') {
            return;
          }
          try {
            if (typeof window.__tofuCollectDiagnostics !== 'function') {
              window.TofuDiag.deliver('{"error":"diagnostics collector missing — web build predates diag_collect.js; Refresh once on a newer server build"}');
              return;
            }
            Promise.resolve(window.__tofuCollectDiagnostics()).then(
              function(s){ window.TofuDiag.deliver(String(s)); },
              function(e){ window.TofuDiag.deliver('{"error":"collector rejected: '+(e&&e.message||e)+'"}'); }
            );
          } catch (e) {
            window.TofuDiag.deliver('{"error":"collector threw: '+(e&&e.message||e)+'"}');
          }
        })();
    """.trimIndent()
    wv.evaluateJavascript(js, null)
}

/** Accept tokens under which offering the camera makes sense. */
private val IMAGE_ACCEPT_TOKENS = setOf(
    "*/*", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".heic",
)

@SuppressLint("SetJavaScriptEnabled")
@Composable
fun WebScreen(
    profile: Profile,
    session: SessionManager,
    diag: DiagLog,
    scope: CoroutineScope,
    onBack: () -> Unit,
) {
    val context = LocalContext.current
    var authPopup by remember(profile.id) { mutableStateOf<WebView?>(null) }
    val webRef = remember { arrayOfNulls<WebView>(1) }
    val verificationJob = remember { arrayOfNulls<Job>(1) }
    val reauthJob = remember { arrayOfNulls<Job>(1) }
    val downloadJob = remember { arrayOfNulls<Job>(1) }
    val currentHidden = remember { booleanArrayOf(false) }

    // Load progress (0..100) from the chrome client. A WebView shell has no
    // browser chrome, so without this the screen is blank-then-content with no
    // feedback — indistinguishable from the white-screen failure mode we hit on
    // the Shanghai server. The overlay hides once the first paint lands.
    var progress by remember(profile.id) { mutableIntStateOf(0) }
    var firstLoadDone by remember(profile.id) { mutableStateOf(false) }
    var toolsOpen by remember(profile.id) { mutableStateOf(false) }

    // FIFO queue of parked TLS failures from ReauthWebViewClient, awaiting the
    // user's proceed-once / cancel decision. Overlapping challenges are queued
    // rather than overwriting an uncalled SslErrorHandler.
    var sslErrorQueue by remember(profile.id) {
        mutableStateOf<List<Pair<SslErrorHandler, String>>>(emptyList())
    }

    // A main-frame load failure parked by ReauthWebViewClient (transport error
    // or the proxy's 5xx page while the sandbox wakes). The WebView's built-in
    // error page is a dead end on a phone — no address bar, no reload affordance
    // — so the reason is shown on a native cover with an explicit Retry button.
    var loadFailure by remember(profile.id) { mutableStateOf<String?>(null) }

    // "Report a problem" sheet visibility, plus the last web-collector result.
    // The web blob is collected when the sheet opens (the SPA may still answer
    // even when a load failed) and merged into whatever action the user takes.
    var reportOpen by remember(profile.id) { mutableStateOf(false) }
    var webDiagnostics by remember { mutableStateOf<String?>(null) }

    // Safe downloads on API 26–28 use SAF CreateDocument (no WRITE_EXTERNAL_STORAGE);
    // API 29+ streams straight to MediaStore.Downloads inside the app's OkHttp boundary.
    val pendingSafDownload = remember { arrayOfNulls<PendingSafDownload>(1) }
    val createDocumentLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.CreateDocument("*/*"),
    ) { targetUri ->
        val pending = pendingSafDownload[0]
        pendingSafDownload[0] = null
        if (targetUri == null || pending == null) return@rememberLauncherForActivityResult
        Toast.makeText(context, context.getString(R.string.web_downloading, pending.fileName), Toast.LENGTH_SHORT).show()
        downloadJob[0] = scope.launch(Dispatchers.IO) {
            try {
                val out = context.contentResolver.openOutputStream(targetUri)
                    ?: throw IOException("Could not open destination")
                out.use { stream ->
                    when (pending) {
                        is PendingSafDownload.Http -> session.downloadToStream(profile, pending.url, stream)
                        is PendingSafDownload.Bytes -> { stream.write(pending.bytes); stream.flush() }
                    }
                }
                withContext(Dispatchers.Main) {
                    Toast.makeText(context, context.getString(R.string.web_download_saved, pending.fileName), Toast.LENGTH_SHORT).show()
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                diag.exception("Download", e)
                withContext(Dispatchers.Main) {
                    Toast.makeText(
                        context,
                        context.getString(R.string.web_download_failed, e.message.orEmpty()),
                        Toast.LENGTH_LONG,
                    ).show()
                }
            }
        }
    }

    fun startHttpDownload(url: String, contentDisposition: String?, mimeType: String?) {
        if (!LocalKernelCookie.webViewMayLoad(profile, url)) {
            diag.record("W", "Download", "blocked download from reserved loopback host")
            Toast.makeText(context, context.getString(R.string.web_download_unsupported), Toast.LENGTH_SHORT).show()
            return
        }
        val fileName = URLUtil.guessFileName(url, contentDisposition, mimeType)
        val effectiveMime = mimeType?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            pendingSafDownload[0] = PendingSafDownload.Http(fileName, effectiveMime, url)
            try {
                createDocumentLauncher.launch(fileName)
            } catch (e: Exception) {
                pendingSafDownload[0] = null
                diag.exception("Download", e)
                Toast.makeText(context, context.getString(R.string.web_download_failed, e.message.orEmpty()), Toast.LENGTH_LONG).show()
            }
            return
        }
        Toast.makeText(context, context.getString(R.string.web_downloading, fileName), Toast.LENGTH_SHORT).show()
        downloadJob[0] = scope.launch(Dispatchers.IO) {
            try {
                writeToMediaStoreDownloads(context, fileName, effectiveMime) { stream ->
                    session.downloadToStream(profile, url, stream)
                }
                withContext(Dispatchers.Main) {
                    Toast.makeText(context, context.getString(R.string.web_download_saved, fileName), Toast.LENGTH_SHORT).show()
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                diag.exception("Download", e)
                withContext(Dispatchers.Main) {
                    Toast.makeText(
                        context,
                        context.getString(R.string.web_download_failed, e.message.orEmpty()),
                        Toast.LENGTH_LONG,
                    ).show()
                }
            }
        }
    }

    fun saveDecodedDataUrl(fileName: String, fallbackMime: String?, dataUrl: String) {
        val decoded = decodeDataUrl(dataUrl)
        if (decoded == null) {
            Toast.makeText(context, context.getString(R.string.web_download_unsupported), Toast.LENGTH_SHORT).show()
            return
        }
        val (detectedMime, bytes) = decoded
        val effectiveMime = fallbackMime?.takeIf { it.isNotBlank() } ?: detectedMime
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            pendingSafDownload[0] = PendingSafDownload.Bytes(fileName, effectiveMime, bytes)
            try {
                createDocumentLauncher.launch(fileName)
            } catch (e: Exception) {
                pendingSafDownload[0] = null
                diag.exception("Download", e)
                Toast.makeText(context, context.getString(R.string.web_download_failed, e.message.orEmpty()), Toast.LENGTH_LONG).show()
            }
            return
        }
        downloadJob[0] = scope.launch(Dispatchers.IO) {
            try {
                writeToMediaStoreDownloads(context, fileName, effectiveMime) { stream ->
                    stream.write(bytes)
                    stream.flush()
                }
                withContext(Dispatchers.Main) {
                    Toast.makeText(context, context.getString(R.string.web_download_saved, fileName), Toast.LENGTH_SHORT).show()
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                diag.exception("Download", e)
                withContext(Dispatchers.Main) {
                    Toast.makeText(
                        context,
                        context.getString(R.string.web_download_failed, e.message.orEmpty()),
                        Toast.LENGTH_LONG,
                    ).show()
                }
            }
        }
    }

    // A getUserMedia() request that arrived before the runtime RECORD_AUDIO
    // permission was granted, parked here until micLauncher returns a result.
    val pendingMicRequest = remember { arrayOfNulls<PermissionRequest>(1) }
    val micLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        diag.record(if (granted) "I" else "W", "Microphone", "permission granted=$granted")
        val req = pendingMicRequest[0]
        pendingMicRequest[0] = null
        if (req != null) {
            if (granted) req.grant(arrayOf(PermissionRequest.RESOURCE_AUDIO_CAPTURE))
            else req.deny()
        }
    }

    // The SPA's "+" attach button triggers <input type="file">.click(). A
    // WebView does NOT open a system picker for that on its own — the host must
    // implement onShowFileChooser and launch an intent itself. The pending
    // ValueCallback is parked here until the picker returns, mirroring the mic
    // flow above. CRITICAL: the callback MUST be invoked exactly once (with the
    // selected URIs, or null on cancel); leaving it pending permanently wedges
    // the <input> so it can never reopen.
    val pendingFileCallback = remember { arrayOfNulls<ValueCallback<Array<Uri>>>(1) }
    // FileProvider uri + staged File of an in-flight camera capture offered alongside
    // the picker (see buildChooserWithCamera); consumed below on OK-with-no-data.
    val pendingCameraUri = remember { arrayOfNulls<Uri>(1) }
    val pendingCameraFile = remember { arrayOfNulls<File>(1) }
    val fileChooserLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        diag.record("I", "FileChooser", "resultCode=${result.resultCode}")
        val cb = pendingFileCallback[0]
        pendingFileCallback[0] = null
        val cameraUri = pendingCameraUri[0]
        pendingCameraUri[0] = null
        val cameraFile = pendingCameraFile[0]
        pendingCameraFile[0] = null
        var usedCameraFile = false
        if (cb != null) {
            val uris = if (result.resultCode == android.app.Activity.RESULT_OK) {
                val data = result.data
                val clip = data?.clipData
                when {
                    // Multi-select: the picker returns the URIs in the Intent's
                    // ClipData, NOT in getData(). The framework's parseResult()
                    // only ever reads getData(), so it silently drops all but one
                    // file on a multi-selection — extract ClipData ourselves and
                    // fall back to parseResult() for the single-file case.
                    clip != null -> Array(clip.itemCount) { clip.getItemAt(it).uri }
                    // Camera capture: OK with NO Intent payload — the photo
                    // sits at the FileProvider uri minted for the chooser.
                    data == null && cameraUri != null -> {
                        usedCameraFile = true
                        arrayOf(cameraUri)
                    }
                    else -> WebChromeClient.FileChooserParams.parseResult(
                        result.resultCode, data,
                    )
                }
            } else {
                null
            }
            cb.onReceiveValue(uris)
        }
        if (!usedCameraFile) {
            cameraFile?.let { runCatching { it.delete() } }
        }
    }

    fun releasePendingCallbacks() {
        pendingFileCallback[0]?.let { cb ->
            pendingFileCallback[0] = null
            runCatching { cb.onReceiveValue(null) }
        }
        pendingCameraUri[0] = null
        pendingCameraFile[0]?.let { f ->
            pendingCameraFile[0] = null
            runCatching { f.delete() }
        }
        pendingMicRequest[0]?.let { req ->
            pendingMicRequest[0] = null
            runCatching { req.deny() }
        }
        pendingSafDownload[0] = null
        if (sslErrorQueue.isNotEmpty()) {
            val pending = sslErrorQueue
            sslErrorQueue = emptyList()
            pending.forEach { (handler, _) -> runCatching { handler.cancel() } }
        }
    }

    // Fold the app lifecycle into the SPA's budget layers: a WebView never
    // flips document.visibilityState when the app backgrounds, so without this
    // signal every foreground-cadence poller (push ping, catalog reconcile,
    // inspector polling, elapsed tickers) keeps hammering the vscode tunnel
    // from the user's pocket. The event contract lives in
    // frontend/src/core/native-bridge.ts; budget layers fold it with
    // document.hidden into one effective-hidden predicate.
    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            val hidden = when (event) {
                Lifecycle.Event.ON_STOP -> { CookieManager.getInstance().flush(); true }
                Lifecycle.Event.ON_START -> false
                else -> return@LifecycleEventObserver
            }
            currentHidden[0] = hidden
            webRef[0]?.evaluateJavascript(
                "(function(){try{document.dispatchEvent(new CustomEvent(" +
                    "'tofu:native-visibility',{detail:{hidden:$hidden}}));}catch(e){}})()",
                null,
            )
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            releasePendingCallbacks()
        }
    }
    BackHandler {
        val popup = authPopup
        val wv = webRef[0]
        when {
            reportOpen -> reportOpen = false
            toolsOpen -> toolsOpen = false
            popup != null -> {
                if (popup.canGoBack()) popup.goBack() else authPopup = null
            }
            loadFailure != null -> onBack()
            wv != null && wv.canGoBack() -> wv.goBack()
            else -> onBack()
        }
    }

    Box(Modifier.fillMaxSize()) {
        AndroidView(
            // Edge-to-edge activity: apply BOTH navigation-bar and IME insets
            // so opening the software keyboard pushes the SPA chat composer
            // cleanly above the keyboard instead of hiding it underneath.
            modifier = Modifier.fillMaxSize().navigationBarsPadding().imePadding(),
            factory = { ctx ->
                WebView(ctx).apply {
                    webRef[0] = this
                    diag.record("I", "TofuShell",
                        "webview created for ${profile.alias}")
                    // Remote-debuggable via chrome://inspect on a connected
                    // desktop — DEBUG BUILDS ONLY. In a release build this would
                    // let any connected desktop inspect (and drive) a WebView
                    // holding live session credentials.
                    WebView.setWebContentsDebuggingEnabled(BuildConfig.DEBUG)
                    TrustedWebBridge.install(
                        this, profile.baseUrl, diagnostics = diag,
                        onDiagnostics = { json ->
                            if (webRef[0] === this@apply) webDiagnostics = json
                        },
                        onReauth = { sender, reason ->
                            if (webRef[0] === sender) (sender.webViewClient as? ReauthWebViewClient)?.requestReauth(sender, reason)
                        },
                        onBlobDownload = { fileName, mimeType, dataUrl ->
                            if (webRef[0] === this@apply) saveDecodedDataUrl(fileName, mimeType, dataUrl)
                        },
                    )
                    settings.javaScriptEnabled = true
                    settings.domStorageEnabled = true        // Tofu uses localStorage/IndexedDB
                    settings.setSupportMultipleWindows(true)
                    settings.databaseEnabled = true
                    settings.cacheMode = android.webkit.WebSettings.LOAD_DEFAULT

                    // Safe app-owned downloads: handles blob:/data:/http(s) without
                    // crashing DownloadManager, leaking cookies, or requiring
                    // WRITE_EXTERNAL_STORAGE on API 26–28.
                    setDownloadListener { url, _, contentDisposition, mimeType, _ ->
                        val lower = url.lowercase()
                        when {
                            lower.startsWith("http://") || lower.startsWith("https://") ->
                                startHttpDownload(url, contentDisposition, mimeType)
                            lower.startsWith("data:") -> {
                                val fileName = URLUtil.guessFileName(url, contentDisposition, mimeType)
                                saveDecodedDataUrl(fileName, mimeType, url)
                            }
                            lower.startsWith("blob:") -> {
                                val fileName = URLUtil.guessFileName(url, contentDisposition, mimeType)
                                val safeMime = mimeType?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
                                val js = """
                                    (function(){
                                      if (typeof TofuDownloadChannel === 'undefined') { return 'no-bridge'; }
                                      fetch(${JSONObject.quote(url)})
                                        .then(function(r){ return r.blob(); })
                                        .then(function(b){
                                          var fr = new FileReader();
                                          fr.onloadend = function(){
                                            if (typeof fr.result === 'string') {
                                              TofuDownloadChannel.postMessage(${JSONObject.quote(fileName)} + '\n' + (b.type || ${JSONObject.quote(safeMime)}) + '\n' + fr.result);
                                            }
                                          };
                                          fr.readAsDataURL(b);
                                        })
                                        .catch(function(){});
                                      return 'ok';
                                    })();
                                """.trimIndent()
                                this@apply.evaluateJavascript(js) { res ->
                                    if (res == "\"no-bridge\"") {
                                        Toast.makeText(ctx, ctx.getString(R.string.web_download_unsupported), Toast.LENGTH_SHORT).show()
                                    }
                                }
                            }
                            else -> Toast.makeText(ctx, ctx.getString(R.string.web_download_unsupported), Toast.LENGTH_SHORT).show()
                        }
                    }
                    // Honor the SPA's <meta viewport width=device-width> exactly
                    // like Chrome. Without useWideViewPort the WebView ignores
                    // the meta and lays out at the raw control width, so the
                    // computed innerWidth lands on the wrong side of the SPA's
                    // 768/1024 responsive breakpoints (core.js TOFU_BP) and the
                    // tablet renders a different layout than Chrome on the same
                    // device.
                    //
                    // NOTE: loadWithOverviewMode was tried alongside this in
                    // v0.1.3 but is deliberately NOT set — it forces a
                    // zoom-to-fit initial layout that can collapse the page to
                    // ~0 height (the "flash-then-blank" / black-line regression).
                    // useWideViewPort alone delivers the Chrome-parity width.
                    settings.useWideViewPort = true
                    val cm = CookieManager.getInstance()
                    cm.setAcceptCookie(true)
                    cm.setAcceptThirdPartyCookies(this, true) // gateway host != Tofu host

                    // Mirror JS console output to logcat (tag TofuWebConsole)
                    // and bridge the SPA's mic (getUserMedia) request to the
                    // app's runtime RECORD_AUDIO permission.
                    webChromeClient = object : WebChromeClient() {
                        override fun onProgressChanged(view: WebView, newProgress: Int) {
                            progress = newProgress
                        }

                        override fun onConsoleMessage(m: ConsoleMessage): Boolean {
                            val origin = ServerUrl.parse(profile.baseUrl)?.origin ?: return false
                            if (!TrustedWebBridge.accepts(profile.baseUrl, this@apply.url, origin, true)) return false
                            val line = "[${m.messageLevel()}] ${m.message()} " +
                                "(${m.sourceId()}:${m.lineNumber()})"
                            Log.i("TofuWebConsole", ClientReport.redact(line))
                            diag.record(
                                consoleLevelLetter(m.messageLevel()),
                                "TofuWebConsole",
                                "${m.message()} (${m.sourceId()}:${m.lineNumber()})",
                            )
                            return true
                        }


                        // The SPA calls window.open() for outbound links (docs,
                        // issue trackers, OAuth providers). A WebView has no
                        // second window — the default is to silently DROP the
                        // navigation, a dead link with zero feedback. Route it
                        // to the system browser instead.
                        override fun onCreateWindow(
                            view: WebView,
                            isDialog: Boolean,
                            isUserGesture: Boolean,
                            resultMsg: Message,
                        ): Boolean {
                            val authClient = view.webViewClient as? ReauthWebViewClient
                            if (authClient?.isInteractiveAuth() != true) {
                                view.hitTestResult?.extra?.let { openExternal(view.context, Uri.parse(it)) }
                                return false
                            }
                            if (authPopup != null) return false // one owned sign-in window at a time
                            val popup = WebView(view.context)
                            popup.settings.javaScriptEnabled = true
                            popup.settings.domStorageEnabled = true
                            CookieManager.getInstance().setAcceptThirdPartyCookies(popup, true)
                            popup.webViewClient = ReauthWebViewClient(
                                profile.copy(authType = AuthType.INTERACTIVE_SSO), onReauth = {}, diagnostics = diag,
                                onExternalUrl = { uri -> openExternal(popup.context, uri) },
                                onRendererGone = { authPopup = null },
                            )
                            popup.webChromeClient = object : WebChromeClient() {
                                override fun onCloseWindow(window: WebView) {
                                    authPopup = null
                                    view.loadUrl(profile.baseUrl)
                                }
                            }
                            val transport = resultMsg.obj as? WebView.WebViewTransport
                            if (transport == null) { popup.destroy(); return false }
                            authPopup = popup
                            transport.webView = popup
                            resultMsg.sendToTarget()
                            return true
                        }

                        override fun onShowFileChooser(
                            webView: WebView,
                            filePathCallback: ValueCallback<Array<Uri>>,
                            fileChooserParams: FileChooserParams,
                        ): Boolean {
                            // Discard any stale callback from a picker that was
                            // never resolved (defensive — should not happen).
                            pendingFileCallback[0]?.onReceiveValue(null)
                            pendingFileCallback[0] = filePathCallback
                            val intent = try {
                                fileChooserParams.createIntent()
                            } catch (e: Exception) {
                                diag.exception("FileChooser", e)
                                Log.w("TofuFileChooser", "createIntent failed: ${e.javaClass.simpleName}")
                                null
                            }
                            if (intent == null) {
                                pendingFileCallback[0] = null
                                return false
                            }
                            // Honor the SPA input's `multiple` attribute.
                            if (fileChooserParams.mode ==
                                FileChooserParams.MODE_OPEN_MULTIPLE
                            ) {
                                intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                            }
                            // The SPA's #fileInput `accept` mixes dozens of bare
                            // extensions (.pdf/.docx/.py/.md…) that are NOT valid
                            // MIME types. createIntent() copies acceptTypes into
                            // intent.type verbatim; some OEM pickers, handed a
                            // token they can't parse, filter the list down to
                            // images-only or to nothing — the window opens but
                            // no PDF/doc is selectable. So when any accept token
                            // is non-standard, widen intent.type to */* and pass
                            // the *valid* MIME hints via EXTRA_MIME_TYPES (capable
                            // pickers still narrow; broken ones show everything).
                            val acceptTypes = fileChooserParams.acceptTypes
                                ?.filter { it.isNotBlank() }
                                .orEmpty()
                            val hasNonStandard = acceptTypes.any { !it.contains('/') }
                            if (hasNonStandard) {
                                intent.type = "*/*"
                                val mimeHints = acceptTypes
                                    .filter { it.contains('/') }
                                    .toTypedArray()
                                if (mimeHints.isNotEmpty()) {
                                    intent.putExtra(Intent.EXTRA_MIME_TYPES, mimeHints)
                                }
                            }
                            // Offer the camera alongside the picker when images
                            // are acceptable — a phone's natural attachment is
                            // often a fresh photo (whiteboard, error dialog).
                            val wantsImages = acceptTypes.isEmpty() || acceptTypes.any {
                                val t = it.lowercase()
                                t.startsWith("image/") || t in IMAGE_ACCEPT_TOKENS
                            }
                            val launchIntent = if (wantsImages) {
                                buildChooserWithCamera(ctx, intent, pendingCameraUri, pendingCameraFile) ?: intent
                            } else {
                                intent
                            }
                            return try {
                                fileChooserLauncher.launch(launchIntent)
                                true
                            } catch (e: Exception) {
                                diag.exception("FileChooser", e)
                                Log.w("TofuFileChooser", "launch failed: ${e.javaClass.simpleName}")
                                pendingFileCallback[0] = null
                                pendingCameraUri[0] = null
                                pendingCameraFile[0]?.let { runCatching { it.delete() } }
                                pendingCameraFile[0] = null
                                filePathCallback.onReceiveValue(null)
                                false
                            }
                        }

                        override fun onPermissionRequest(request: PermissionRequest) {
                            if (!TrustedWebBridge.accepts(profile.baseUrl, this@apply.url, request.origin.toString(), true)) {
                                request.deny()
                                return
                            }
                            val wantsAudio = request.resources.any {
                                it == PermissionRequest.RESOURCE_AUDIO_CAPTURE
                            }
                            // Only the mic is bridged; deny anything else
                            // (camera, protected media) the shell doesn't need.
                            if (!wantsAudio) {
                                request.deny()
                                return
                            }
                            val held = ctx.checkSelfPermission(
                                Manifest.permission.RECORD_AUDIO,
                            ) == PackageManager.PERMISSION_GRANTED
                            if (held) {
                                request.grant(arrayOf(PermissionRequest.RESOURCE_AUDIO_CAPTURE))
                            } else {
                                // Deny any superseded pending request so JS Promises never hang forever.
                                pendingMicRequest[0]?.let { previous -> runCatching { previous.deny() } }
                                pendingMicRequest[0] = request
                                micLauncher.launch(Manifest.permission.RECORD_AUDIO)
                            }
                        }
                    }

                    val client = ReauthWebViewClient(
                        profile, diagnostics = diag,
                        onReauth = { view ->
                            reauthJob[0]?.cancel()
                            reauthJob[0] = scope.launch(Dispatchers.Main) {
                                val authClient = view.webViewClient as? ReauthWebViewClient
                                var settled = false
                                try {
                                    val result = session.login(profile)
                                    if (webRef[0] !== view) return@launch
                                    when (result) {
                                        is LoginResult.Success -> view.reload()
                                        is LoginResult.Incompatible -> loadFailure = result.message
                                        is LoginResult.NeedsInteractiveSso -> {
                                            authClient?.beginInteractiveAuth()
                                            view.loadUrl(profile.baseUrl)
                                        }
                                        else -> Unit
                                    }
                                    settled = true
                                    authClient?.reauthSettled(
                                        succeeded = InteractiveSso.shouldOpenWebView(result),
                                        fatal = result is LoginResult.BadCredentials,
                                    )
                                    diag.record(
                                        if (result is LoginResult.Success) "I" else "W",
                                        "TofuAuth",
                                        "headless re-auth: ${result.javaClass.simpleName}",
                                    )
                                } catch (e: CancellationException) {
                                    throw e
                                } catch (e: Exception) {
                                    diag.exception("TofuAuth", e)
                                } finally {
                                    if (!settled) {
                                        authClient?.reauthSettled(succeeded = false)
                                    }
                                }
                            }
                        },
                        onRendererGone = {
                            // Renderer died (crash / OOM) → the page is a dead
                            // blank surface; return to the profile list.
                            diag.record("E", "TofuShell",
                                "renderer process gone")
                            scope.launch(Dispatchers.Main) { onBack() }
                        },
                        onPageDone = { view, url ->
                            firstLoadDone = true
                            diag.record("I", "TofuLoad", "page loaded: ${ServerUrl.parse(url)?.let { it.origin + it.httpUrl.encodedPath } ?: "unknown"}")
                            // Re-dispatch current native visibility so a page that finished
                            // loading while backgrounded starts with accurate hidden state.
                            view.evaluateJavascript(
                                "(function(){try{document.dispatchEvent(new CustomEvent(" +
                                    "'tofu:native-visibility',{detail:{hidden:${currentHidden[0]}}}));}catch(e){}})()",
                                null,
                            )
                            // An INTERACTIVE_SSO sign-in completes INSIDE the
                            // WebView, so no OkHttp response ever stamps
                            // cookieHost. Cancel any stale in-flight verification
                            // so rapid SSO redirects always verify the final landing URL.
                            val authClient = view.webViewClient as? ReauthWebViewClient
                            if (authClient?.needsInteractiveVerification() == true) {
                                verificationJob[0]?.cancel()
                                verificationJob[0] = scope.launch {
                                    if (authClient.claimPasswordContinuation(url)) {
                                        val resumed = session.resumePasswordSignIn(profile, url)
                                        if (webRef[0] !== view) return@launch
                                        if (resumed is LoginResult.Success) {
                                            // Exit interactive auth back to HEADLESS so future
                                            // 401 reauth and external links work normally.
                                            authClient.endInteractiveAuth()
                                            view.loadUrl(profile.baseUrl)
                                            return@launch
                                        }
                                        if (resumed is LoginResult.Incompatible) {
                                            loadFailure = resumed.message
                                            return@launch
                                        }
                                        if (resumed is LoginResult.BadCredentials) {
                                            Toast.makeText(view.context, view.context.getString(R.string.list_wrong_password, profile.alias), Toast.LENGTH_LONG).show()
                                        }
                                    }
                                    val verified = session.noteInteractiveSignIn(
                                        profile.copy(authType = AuthType.INTERACTIVE_SSO), url,
                                    )
                                    if (verified && webRef[0] === view) authClient.noteVerifiedInteractiveSession()
                                }
                            }
                            // Viewport-parity probe: log the WebView's computed
                            // layout width + DPR so breakpoint agreement with
                            // Chrome (SPA TOFU_BP 768/1024, core.js) can be
                            // VERIFIED from logcat on a real device rather than
                            // assumed from useWideViewPort alone. Tag: TofuViewport.
                            view.evaluateJavascript(
                                "(function(){try{return JSON.stringify({" +
                                    "innerWidth:window.innerWidth," +
                                    "dpr:window.devicePixelRatio," +
                                    "screenW:window.screen&&window.screen.width," +
                                    "band:(window.innerWidth<=768?'mobile':" +
                                    "(window.innerWidth<=1024?'tablet':'desktop'))" +
                                    "});}catch(e){return 'probe-error:'+e;}})()",
                            ) { r -> Log.i("TofuViewport", "viewport=$r") }
                        },
                        onReauthExhausted = {
                            // The session can no longer be re-established
                            // headlessly (password changed / gateway down) —
                            // drop to the profile list, which has the controls
                            // and copy to fix it, instead of leaving a page
                            // that 401s forever.
                            scope.launch(Dispatchers.Main) {
                                diag.record("E", "TofuAuth",
                                    "re-auth exhausted; returning to the list")
                                Toast.makeText(
                                    ctx,
                                    ctx.getString(R.string.web_session_expired),
                                    Toast.LENGTH_LONG,
                                ).show()
                                onBack()
                            }
                        },
                        onSslError = { handler, error ->
                            diag.record("W", "TofuTls", error.toString())
                            sslErrorQueue = sslErrorQueue + (handler to error.toString())
                        },
                        onExternalUrl = { uri -> openExternal(ctx, uri) },
                        onMainFrameFailure = { reason ->
                            diag.record("E", "TofuLoad", reason)
                            scope.launch(Dispatchers.Main) { loadFailure = reason }
                        },
                    )
                    webViewClient = client
                    loadUrl(profile.baseUrl)
                }
            },
            // AndroidView does NOT destroy its view on disposal, and a WebView
            // holds a renderer process + native resources. Leaving a server
            // (or a renderer-death return) without this leaked a live WebView
            // per visit. Detach + destroy so the process can be reclaimed.
            onRelease = { webView ->
                webRef[0] = null
                releasePendingCallbacks()
                authPopup = null
                try {
                    webView.stopLoading()
                    verificationJob[0]?.cancel()
                    reauthJob[0]?.cancel()
                    downloadJob[0]?.cancel()
                    CookieManager.getInstance().flush()
                    webView.loadUrl("about:blank")
                    (webView.parent as? android.view.ViewGroup)?.removeView(webView)
                    webView.destroy()
                } catch (e: Exception) {
                    diag.exception("WebRelease", e)
                    Log.w("TofuWebScreen", "webview release failed: ${e.javaClass.simpleName}")
                }
            },
        )

        authPopup?.let { popup ->
            Dialog(onDismissRequest = { authPopup = null }) {
                Column(Modifier.fillMaxSize().background(MaterialTheme.colorScheme.surface)) {
                    TextButton(onClick = { authPopup = null; webRef[0]?.loadUrl(profile.baseUrl) }) {
                        Text(stringResource(R.string.web_close_sign_in))
                    }
                    TextButton(onClick = { copyDiagnostics(context, diag, profile, webDiagnostics) }) {
                        Text(stringResource(R.string.diagnostics_copy))
                    }
                    AndroidView(
                        factory = { popup }, modifier = Modifier.weight(1f),
                        onRelease = { child -> child.stopLoading(); CookieManager.getInstance().flush(); child.destroy() },
                    )
                }
            }
        }

        // Branded first-load cover. Without it the user stares at a white
        // rectangle while the SPA boots, which is indistinguishable from the
        // white-screen FAILURE mode — so a slow server read as a broken app.
        // Covers only the FIRST load; later navigations use the thin bar below.
        AnimatedVisibility(
            visible = !firstLoadDone,
            exit = fadeOut(animationSpec = tween(220)),
        ) {
            LoadingCover(profile.alias, progress)
        }

        // Thin determinate progress line for subsequent navigations/reloads —
        // the one piece of browser chrome a shell genuinely needs.
        if (firstLoadDone && progress in 1..99) {
            LinearProgressIndicator(
                progress = { progress / 100f },
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .statusBarsPadding()
                    .fillMaxWidth(),
                color = MaterialTheme.colorScheme.primary,
                trackColor = Color.Transparent,
                strokeCap = StrokeCap.Butt,
            )
        }

        // Main-frame failure cover: the WebView's own error page is a dead end
        // on a phone, so failures park here with the reason and a real Retry
        // button. Retry clears the cover and reloads; if the sandbox is still
        // waking the client re-parks the failure and the cover returns.
        loadFailure?.let { reason ->
            LoadFailureCover(
                alias = profile.alias,
                reason = reason,
                onRetry = {
                    loadFailure = null
                    val wv = webRef[0]
                    val currentUrl = wv?.url
                    if (currentUrl.isNullOrBlank() || currentUrl == "about:blank") {
                        wv?.loadUrl(profile.baseUrl)
                    } else {
                        wv?.reload()
                    }
                },
                onCopy = { copyDiagnostics(context, diag, profile, webDiagnostics) },
                onReport = {
                    webDiagnostics = null
                    reportOpen = true
                    collectWebDiagnostics(webRef[0])
                },
                onBackToServers = onBack,
            )
        }

        // Affordances the WebView shell otherwise lacks (no address bar/menu).
        // Collapsed to a SINGLE handle by default so shell controls never
        // obscure the SPA's own top-right controls. Tap to reveal actions.
        Column(
            modifier = Modifier
                .align(Alignment.TopEnd)
                .statusBarsPadding()
                .padding(10.dp),
            horizontalAlignment = Alignment.End,
            verticalArrangement = Arrangement.spacedBy(9.dp),
        ) {
            SmallFloatingActionButton(
                onClick = { toolsOpen = !toolsOpen },
                containerColor = MaterialTheme.colorScheme.surface,
                contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.alpha(if (toolsOpen) 0.95f else 0.4f),
            ) {
                Icon(
                    if (toolsOpen) Icons.Filled.Close else Icons.Filled.MoreVert,
                    contentDescription = stringResource(
                        if (toolsOpen) R.string.web_hide_tools else R.string.web_show_tools,
                    ),
                )
            }
            AnimatedVisibility(toolsOpen) {
                Column(
                    horizontalAlignment = Alignment.End,
                    verticalArrangement = Arrangement.spacedBy(9.dp),
                ) {
                    SmallFloatingActionButton(
                        onClick = { openExternal(context, Uri.parse(profile.baseUrl)); toolsOpen = false },
                        containerColor = MaterialTheme.colorScheme.surface,
                        contentColor = MaterialTheme.colorScheme.onSurface,
                    ) {
                        Icon(Icons.Filled.OpenInBrowser, contentDescription = stringResource(R.string.web_open_browser))
                    }
                    SmallFloatingActionButton(
                        onClick = { webRef[0]?.reload(); toolsOpen = false },
                        containerColor = MaterialTheme.colorScheme.surface,
                        contentColor = MaterialTheme.colorScheme.onSurface,
                    ) {
                        Icon(
                            Icons.Filled.Refresh,
                            contentDescription = stringResource(R.string.web_reload_cd),
                        )
                    }
                    SmallFloatingActionButton(
                        onClick = {
                            webDiagnostics = null
                            reportOpen = true
                            collectWebDiagnostics(webRef[0])
                            toolsOpen = false
                        },
                        containerColor = MaterialTheme.colorScheme.surface,
                        contentColor = MaterialTheme.colorScheme.onSurface,
                    ) {
                        Icon(
                            Icons.Filled.BugReport,
                            contentDescription = stringResource(R.string.web_report_cd),
                        )
                    }
                }
            }
        }

        // Head of the parked TLS failure queue: the USER decides, once per challenge.
        sslErrorQueue.firstOrNull()?.let { (handler, description) ->
            AlertDialog(
                onDismissRequest = {
                    handler.cancel()
                    sslErrorQueue = sslErrorQueue.drop(1)
                },
                title = { Text(stringResource(R.string.web_cert_title)) },
                text = {
                    Text(stringResource(R.string.web_cert_body, description))
                },
                confirmButton = {
                    TextButton(onClick = {
                        handler.proceed()
                        sslErrorQueue = sslErrorQueue.drop(1)
                    }) { Text(stringResource(R.string.web_proceed_once)) }
                },
                dismissButton = {
                    TextButton(onClick = {
                        handler.cancel()
                        sslErrorQueue = sslErrorQueue.drop(1)
                    }) { Text(stringResource(R.string.action_cancel)) }
                },
            )
        }

        // The single support surface. Opened from the tools handle or the
        // failure cover; builds a bounded, redacted payload and offers the
        // system share sheet, the clipboard, and an upload to the connected
        // server.
        if (reportOpen) {
            ReportProblemSheet(
                title = stringResource(R.string.report_title_with, profile.alias),
                dataSummary = reportSummary(diag, profile, webDiagnostics != null),
                canSendToServer = true,
                onDismiss = { reportOpen = false },
                buildReport = { note ->
                    buildClientReport(diag, profile, note, webDiagnostics)
                },
                sendToServer = { json -> session.submitReport(profile, json) },
            )
        }
    }
}

/**
 * Full-bleed cover for a main-frame load that FAILED (transport error or the
 * proxy's 5xx while the sandbox wakes). The WebView's built-in error page has
 * no retry affordance and the shell has no address bar — without this the user
 * is stranded. Deliberately opaque, like the loading cover.
 */
@Composable
private fun LoadFailureCover(
    alias: String,
    reason: String,
    onRetry: () -> Unit,
    onReport: () -> Unit,
    onCopy: () -> Unit,
    onBackToServers: () -> Unit,
) {
    Column(
        Modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background)
            .padding(32.dp),
        verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        ServerAvatar(alias, size = 60)
        Spacer(Modifier.height(18.dp))
        Text(
            stringResource(R.string.web_couldnt_load, alias),
            style = MaterialTheme.typography.titleMedium,
            color = MaterialTheme.colorScheme.onBackground,
        )
        Spacer(Modifier.height(8.dp))
        Text(
            reason,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.height(22.dp))
        androidx.compose.material3.Button(onClick = onRetry, shape = TofuButtonShape) {
            Text(stringResource(R.string.web_retry))
        }
        Spacer(Modifier.height(4.dp))
        TextButton(onClick = onCopy) { Text(stringResource(R.string.diagnostics_copy)) }
        TextButton(onClick = onReport) {
            Text(stringResource(R.string.report_title))
        }
        TextButton(onClick = onBackToServers) {
            Text(stringResource(R.string.web_back_to_servers))
        }
    }
}

/**
 * Full-bleed cover shown until the SPA's first paint: the server's identity
 * tile, its name, and real load progress. Deliberately opaque — it must hide
 * the WebView's white default background, which is the whole point.
 */
@Composable
private fun LoadingCover(alias: String, progress: Int) {
    Column(
        Modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background),
        verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        ServerAvatar(alias, size = 60)
        Spacer(Modifier.height(18.dp))
        Text(
            alias,
            style = MaterialTheme.typography.titleMedium,
            color = MaterialTheme.colorScheme.onBackground,
        )
        Spacer(Modifier.height(6.dp))
        Text(
            if (progress > 0) {
                stringResource(R.string.web_loading, progress)
            } else {
                stringResource(R.string.web_connecting)
            },
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.height(22.dp))
        LinearProgressIndicator(
            progress = { (progress / 100f).coerceAtLeast(0.04f) },
            modifier = Modifier.width(160.dp),
            color = MaterialTheme.colorScheme.primary,
            trackColor = MaterialTheme.colorScheme.surfaceVariant,
        )
    }
}
