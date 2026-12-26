package com.tofu.client.session

import com.tofu.client.runtime.LocalKernelEndpoint
import com.tofu.client.runtime.LocalKernelState
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.launch
import okhttp3.OkHttpClient
import okhttp3.Request

/**
 * When "This phone" keeps running (design defaults, decided): while a task
 * runs, while a schedule is enabled, or while the user keeps it running;
 * otherwise it stops once the user puts another kernel in front or leaves the
 * app. Unknown work or schedules count as present: the kernel is never stopped
 * on a guess, the same fail-busy rule as the server's own quiescence probe.
 */
object LocalKernelPolicy {
    fun keepRunning(keepRunningToggle: Boolean, inFront: Boolean, appVisible: Boolean, runningWork: Boolean?, enabledSchedule: Boolean?): Boolean =
        keepRunningToggle || (inFront && appVisible) || runningWork != false || enabledSchedule != false
}

/** What the running local kernel reports about its own activity; null = could not tell. */
interface LocalKernelActivity {
    /**
     * A task is running (`GET /health/quiescence`). `null` means the kernel could
     * not tell — it has no engine to look at, or it answered a body this app
     * cannot read as a measurement. `null` is never "idle".
     */
    suspend fun runningWork(endpoint: LocalKernelEndpoint): Boolean?

    /** At least one schedule is enabled (`GET /api/v4/scheduler/tasks`). */
    suspend fun enabledSchedule(endpoint: LocalKernelEndpoint): Boolean?
}

/**
 * Applies [LocalKernelPolicy] and feeds the runtime's wakelock hook
 * (`LocalKernel.setHasRunningWork`).
 *
 * Event-driven: every change of the kernel's state, the front kernel, the
 * app's visibility or the "Keep running" toggle re-evaluates at once. Nothing
 * is decided before the kernel is Ready, because only a ready kernel can say
 * whether it is busy. While the user looks at This phone, nothing is read:
 * the kernel stays and the screen keeps the device awake. Away from it (another
 * kernel in front, or the app left), the kernel's running-work signal is read
 * at the app's existing server-status cadence
 * ([ServerLifecycle.START_POLL_INTERVAL_MS], also the cadence at which the
 * desktop supervisor polls the same `/health/quiescence` before a deferred
 * restart): it holds the partial wakelock while a task runs, and stops the
 * kernel once nothing runs and no schedule is enabled. An answer the kernel
 * cannot make (`null`) neither stops it nor releases the wakelock: the kernel
 * stays, so the work it may be running keeps the CPU it needs. Schedules are
 * read when that decision first comes up and again whenever a task has just
 * finished (a one-shot schedule may have been its trigger).
 */
class LocalKernelLifecycle(
    private val kernel: StateFlow<LocalKernelState>,
    private val inFront: StateFlow<Boolean>,
    private val appVisible: StateFlow<Boolean>,
    private val keepRunning: StateFlow<Boolean>,
    private val activity: LocalKernelActivity,
    private val setHasRunningWork: (Boolean) -> Unit,
    private val stop: () -> Unit,
    private val pollMs: Long = ServerLifecycle.START_POLL_INTERVAL_MS,
) {
    private data class Inputs(val kernel: LocalKernelState, val inFront: Boolean, val appVisible: Boolean, val keepRunning: Boolean)

    fun start(scope: CoroutineScope): Job = scope.launch {
        combine(kernel, inFront, appVisible, keepRunning) { k, front, visible, keep -> Inputs(k, front, visible, keep) }
            .collectLatest(::supervise)
    }

    private suspend fun supervise(inputs: Inputs) {
        val ready = inputs.kernel as? LocalKernelState.Ready
        if (ready == null || (inputs.inFront && inputs.appVisible)) {
            setHasRunningWork(false)
            return
        }
        var previousWork: Boolean? = null
        var schedule: Boolean? = null
        while (true) {
            val work = activity.runningWork(ready.endpoint)
            // Hold the partial CPU wakelock ONLY on a measured busy reading (`work == true`).
            // On transient `unknown`/HTTP errors (`work == null`), the kernel still stays
            // running (`LocalKernelPolicy.keepRunning`), without draining battery via an
            // indefinite wakelock.
            setHasRunningWork(work == true)
            if (!inputs.keepRunning && work == false) {
                if (schedule == null || previousWork != false) schedule = activity.enabledSchedule(ready.endpoint)
                if (!LocalKernelPolicy.keepRunning(inputs.keepRunning, inputs.inFront, inputs.appVisible, work, schedule)) {
                    setHasRunningWork(false)
                    stop()
                    return
                }
            }
            previousWork = work
            delay(pollMs)
        }
    }
}

/**
 * [LocalKernelActivity] over the kernel's existing HTTP surface, as native
 * calls with `Authorization: Bearer <install secret>` (launch contract §6):
 * - `GET /health/quiescence`
 *   (`packages/tofu-front-rs/host/src/routes/quiescence.rs`): the engine's live
 *   attempt count. The body says which of the two it is — `"state":"measured"`
 *   with `quiet`/`in_flight` a reading of the engine's registry, or
 *   `"state":"unknown"` with `quiet: null` and the reason it could not look.
 *   Only a measured answer decides anything. A kernel that predates `state`
 *   answered the constant `"quiet":true` without reading anything, so its
 *   `true` is not evidence (its `false` still is: a constant never claimed
 *   work);
 * - `GET /api/v4/scheduler/tasks`: enabled scheduled tasks only (v4
 *   `{"data":{"tasks":[...]},"meta":{...}}` envelope, with fallback for direct
 *   `{"tasks":[...]}`).
 * Blocking I/O: [call] runs each request on its dispatcher. Bodies are parsed
 * in pure Kotlin without `org.json` (not on the pure JVM test classpath).
 */
class HttpLocalKernelActivity(
    private val http: OkHttpClient,
    private val secret: () -> String,
    private val call: suspend (() -> Boolean?) -> Boolean?,
) : LocalKernelActivity {

    override suspend fun runningWork(endpoint: LocalKernelEndpoint): Boolean? = call {
        get(endpoint, "health/quiescence") { body -> parseRunningWork(body) }
    }

    override suspend fun enabledSchedule(endpoint: LocalKernelEndpoint): Boolean? = call {
        get(endpoint, "api/v4/scheduler/tasks", ::parseEnabledSchedule)
    }

    private fun get(endpoint: LocalKernelEndpoint, path: String, read: (String) -> Boolean?): Boolean? = try {
        val request = Request.Builder().url(endpoint.baseUrl + path)
            .header("Authorization", "Bearer ${secret()}")
            .get().build()
        http.newCall(request).execute().use { response ->
            if (response.code == 200) {
                val body = response.readBoundedBody(NATIVE_HTTP_RESPONSE_MAX_BYTES) ?: return null
                read(body)
            } else null
        }
    } catch (unknown: Exception) {
        null // unreachable, or no secret to present: the kernel cannot tell, so nothing is decided on it
    }

    internal companion object {
        private val STATE = Regex("\"state\"\\s*:\\s*\"(measured|unknown)\"")
        private val QUIET = Regex("\"quiet\"\\s*:\\s*(true|false)")

        /**
         * Read `GET /health/quiescence` without `org.json`.
         *
         * `state` is the kernel's own word about what it did: `measured` means
         * `quiet` is a reading of the engine's registry, `unknown` means the
         * front door could not see the engine (no attached source, a dead or
         * still booting execution host) and printed no boolean at all. Unknown
         * is `null` here: neither idle nor busy.
         *
         * A body with no `state` comes from a kernel that answered the constant
         * `{"quiet":true,"quiescent":true,"in_flight":0}` without reading the
         * engine at all. Its `true` is therefore not evidence of an idle engine —
         * but a constant never said `false`, so `quiet:false` still proves work.
         */
        fun parseRunningWork(body: String): Boolean? {
            val quiet = when (QUIET.find(body)?.groupValues?.get(1)) {
                "true" -> true
                "false" -> false
                else -> null
            }
            return when (STATE.find(body)?.groupValues?.get(1)) {
                "measured" -> when (quiet) {
                    true -> false
                    false -> true
                    null -> null // a measured answer without a verdict is not a verdict
                }
                "unknown" -> null
                else -> when (quiet) {
                    false -> true
                    null -> null
                    true -> null // the old front door's constant: no reading, no verdict
                }
            }
        }

        /**
         * Parse `GET /api/v4/scheduler/tasks` (`{"data":{"tasks":[...]},"meta":{...}}`)
         * as well as direct `{"tasks":[...]}` bodies without `org.json`, ignoring any
         * `"tasks"` substrings inside string values or unrelated fields.
         */
        fun parseEnabledSchedule(body: String): Boolean? {
            val start = skipWs(body, 0)
            if (start >= body.length || body[start] != '{') return null
            val dataStart = findObjectMemberValueStart(body, start, "data")
            if (dataStart != null && dataStart < body.length && body[dataStart] == '{') {
                val tasksInData = findObjectMemberValueStart(body, dataStart, "tasks")
                if (tasksInData != null) return nonEmptyJsonArray(body, tasksInData)
            }
            val tasksAtRoot = findObjectMemberValueStart(body, start, "tasks")
            if (tasksAtRoot != null) return nonEmptyJsonArray(body, tasksAtRoot)
            return null
        }

        private fun skipWs(s: String, from: Int): Int {
            var i = from
            while (i < s.length && s[i] in " \t\r\n") i++
            return i
        }

        private fun parseJsonStringEnd(s: String, quoteIdx: Int): Int {
            var i = quoteIdx + 1
            while (i < s.length) {
                val ch = s[i]
                if (ch == '\\') {
                    i += 2
                } else if (ch == '"') {
                    return i + 1
                } else {
                    i++
                }
            }
            return -1
        }

        private fun skipJsonValue(s: String, from: Int): Int {
            var i = skipWs(s, from)
            if (i >= s.length) return -1
            return when (s[i]) {
                '"' -> parseJsonStringEnd(s, i)
                '{', '[' -> {
                    var depth = 0
                    while (i < s.length) {
                        when (s[i]) {
                            '"' -> {
                                i = parseJsonStringEnd(s, i)
                                if (i < 0) return -1
                            }
                            '{', '[' -> { depth++; i++ }
                            '}', ']' -> {
                                depth--; i++
                                if (depth == 0) return i
                            }
                            else -> i++
                        }
                    }
                    -1
                }
                else -> {
                    val start = i
                    while (i < s.length && s[i] !in ",}] \t\r\n") i++
                    if (i == start) -1 else i
                }
            }
        }

        private fun findObjectMemberValueStart(s: String, openBrace: Int, targetKey: String): Int? {
            var i = skipWs(s, openBrace + 1)
            if (i < s.length && s[i] == '}') return null
            while (i < s.length) {
                if (s[i] != '"') return null
                val keyEnd = parseJsonStringEnd(s, i)
                if (keyEnd < 0) return null
                val rawKey = s.substring(i + 1, keyEnd - 1)
                val colon = skipWs(s, keyEnd)
                if (colon >= s.length || s[colon] != ':') return null
                val valStart = skipWs(s, colon + 1)
                if (valStart >= s.length) return null
                if (rawKey == targetKey) return valStart
                val next = skipJsonValue(s, valStart)
                if (next < 0) return null
                val sep = skipWs(s, next)
                if (sep >= s.length) return null
                when (s[sep]) {
                    ',' -> i = skipWs(s, sep + 1)
                    '}' -> return null
                    else -> return null
                }
            }
            return null
        }

        private fun nonEmptyJsonArray(s: String, bracketIdx: Int): Boolean? {
            if (bracketIdx >= s.length || s[bracketIdx] != '[') return null
            val first = skipWs(s, bracketIdx + 1)
            if (first >= s.length) return null
            return s[first] != ']'
        }
    }
}
