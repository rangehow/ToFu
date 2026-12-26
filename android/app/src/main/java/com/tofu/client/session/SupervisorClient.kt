package com.tofu.client.session

import android.util.Log
import android.webkit.CookieManager
import com.tofu.client.data.Profile
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import okhttp3.CookieJar
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import org.json.JSONObject
import java.io.Closeable
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Client for the host-side supervisor daemon (tofu-manager), which the app
 * uses to START and STOP the Tofu server for a profile's [Profile.projectPath].
 *
 * Reachability: the supervisor sits behind the SAME code-server that proxies
 * Tofu, on a sibling proxied port (15000 → 15001), so it inherits the
 * `code-server-session` cookie the profile login already established. No extra
 * auth token — Tofu is a personal app and the code-server password already
 * gates the whole proxy; this class just reuses that cookie.
 *
 * Implements [Closeable] so one ViewModel-owned instance is shared across the
 * server list and closed cleanly in `releaseGraph()` instead of leaking a fresh
 * OkHttp thread/connection pool per card per composition.
 *
 * The HTTP-free URL/endpoint logic lives in [SupervisorUrl] so it is
 * unit-testable without a device.
 */
class SupervisorClient(
    http: OkHttpClient? = null,
    private val diagnostics: DiagLog? = null,
    /** Never a reserved loopback kernel's credential: a supervisor is a URL kernel's host-side daemon. */
    private val cookieProvider: (String) -> String? = { origin ->
        if (LocalKernelCookie.isReservedUrl(origin)) null else CookieManager.getInstance().getCookie(origin)
    },
) : Closeable {
    private val ownsHttp = http == null
    private val closed = AtomicBoolean(false)
    // Control-plane cookies belong to this exact origin, including with an
    // injected client. Never forward them through a redirect to an IdP.
    private val http = DiagnosticHttp.attach(http ?: defaultClient(), diagnostics, "SupervisorHttp")
        .newBuilder().followRedirects(false).followSslRedirects(false).cookieJar(CookieJar.NO_COOKIES).build()

    sealed interface Result {
        /** running state after the call (start/stop/status all report it). */
        data class Ok(val running: Boolean, val body: JSONObject) : Result
        data class Failed(val code: Int, val message: String) : Result
    }

    /** GET /status — synchronous seam (tests); production uses [statusCancellable]. */
    fun status(profile: Profile): Result =
        call(profile, SupervisorUrl.STATUS, method = "GET")

    /** POST /start — synchronous seam (tests); production uses [startCancellable]. */
    fun start(profile: Profile): Result =
        call(profile, SupervisorUrl.START, method = "POST")

    /** POST /stop — synchronous seam (tests); production uses [stopCancellable]. */
    fun stop(profile: Profile): Result =
        call(profile, SupervisorUrl.STOP, method = "POST")

    /** Cancellable GET /status over [awaitBounded] so leaving the screen cancels the live socket. */
    suspend fun statusCancellable(profile: Profile): Result =
        callCancellable(profile, SupervisorUrl.STATUS, method = "GET")

    /** Cancellable POST /start over [awaitBounded]. */
    suspend fun startCancellable(profile: Profile): Result =
        callCancellable(profile, SupervisorUrl.START, method = "POST")

    /** Cancellable POST /stop over [awaitBounded]. */
    suspend fun stopCancellable(profile: Profile): Result =
        callCancellable(profile, SupervisorUrl.STOP, method = "POST")

    override fun close() {
        if (closed.compareAndSet(false, true) && ownsHttp) {
            http.dispatcher.cancelAll()
            http.connectionPool.evictAll()
            http.dispatcher.executorService.shutdown()
        }
    }

    private fun prepareRequest(profile: Profile, endpoint: String, method: String): Pair<Request?, Result.Failed?> {
        if (closed.get()) return null to Result.Failed(0, "supervisor client closed")
        val projectPath = profile.projectPath
        if (projectPath.isNullOrBlank()) {
            return null to Result.Failed(0, "no project path configured")
        }
        if (LocalKernelCookie.isReservedUrl(profile.baseUrl)) {
            return null to Result.Failed(0, LocalKernelCookie.RESERVED_HOST_MESSAGE)
        }
        val base = SupervisorUrl.fromServerUrl(profile.baseUrl)
            ?: return null to Result.Failed(0, "cannot derive supervisor URL from ${profile.baseUrl}")
        val url = SupervisorUrl.endpoint(
            base, endpoint,
            if (method == "GET") projectPath else null,
        )

        diagnostics?.record("I", "Supervisor", "$method $endpoint profile=${profile.alias} projectPath=$projectPath")
        val builder = Request.Builder().url(url)
        // Reuse the profile's live code-server session cookie (same host) —
        // the only gate the supervisor relies on.
        cookieProvider(url)?.takeIf { it.isNotBlank() }?.let { builder.header("Cookie", it) }

        if (method == "POST") {
            val payload = JSONObject().put("projectPath", projectPath).toString()
            builder.post(payload.toRequestBody("application/json".toMediaType()))
        } else {
            builder.get()
        }
        return builder.build() to null
    }

    private fun parseResponse(resp: Response): Result {
        val text = resp.readBoundedBody(NATIVE_HTTP_RESPONSE_MAX_BYTES)
            ?: return Result.Failed(resp.code, "supervisor response exceeded size limit")
        val json = try {
            if (text.isNotBlank()) JSONObject(text) else JSONObject()
        } catch (e: Exception) {
            Log.w(TAG, "non-JSON supervisor response: $e")
            JSONObject()
        }
        if (resp.isSuccessful && json.optBoolean("ok", false)) {
            val msg = json.optString("message", "")
            val alreadyRunning = json.optBoolean("alreadyRunning", false) &&
                !msg.equals("startup already in progress", ignoreCase = true)
            val running = json.optBoolean("running", false) || alreadyRunning
            return Result.Ok(running = running, body = json)
        }
        // tofu-manager returns operational failures (403/409/etc.) in "message"
        // as well as "error"; read both so real explanations are never dropped.
        val err = json.optString("error").ifBlank { json.optString("message") }.ifBlank { "HTTP ${resp.code}" }
        return Result.Failed(resp.code, err)
    }

    private fun call(profile: Profile, endpoint: String, method: String): Result {
        val (request, refusal) = prepareRequest(profile, endpoint, method)
        if (refusal != null) return refusal
        return try {
            http.newCall(request!!).execute().use(::parseResponse)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            diagnostics?.exception("Supervisor", e)
            Log.w(TAG, "supervisor $endpoint failed: ${e.javaClass.simpleName}")
            Result.Failed(0, e.message ?: "network error")
        }
    }

    private suspend fun callCancellable(profile: Profile, endpoint: String, method: String): Result {
        currentCoroutineContext().ensureActive()
        val (request, refusal) = prepareRequest(profile, endpoint, method)
        if (refusal != null) return refusal
        return try {
            http.newCall(request!!).awaitBounded(NATIVE_HTTP_RESPONSE_MAX_BYTES).use(::parseResponse)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            diagnostics?.exception("Supervisor", e)
            Log.w(TAG, "supervisor $endpoint failed: ${e.javaClass.simpleName}")
            Result.Failed(0, e.message ?: "network error")
        }
    }

    companion object {
        private const val TAG = "SupervisorClient"

        fun defaultClient(): OkHttpClient = OkHttpClient.Builder()
            .followRedirects(false).followSslRedirects(false)
            .cookieJar(CookieJar.NO_COOKIES)
            .connectTimeout(10, TimeUnit.SECONDS)
            .readTimeout(40, TimeUnit.SECONDS)   // graceful stop window can be ~12s+
            .build()
    }
}
