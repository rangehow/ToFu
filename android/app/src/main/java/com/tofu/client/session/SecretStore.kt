package com.tofu.client.session

import android.content.Context
import android.content.SharedPreferences
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.withContext
import java.io.IOException
import java.security.KeyStore

/**
 * Encrypted-at-rest credential store, keyed by profile ALIAS (never by URL).
 *
 * Binding the secret to the alias — the stable logical identity — is what lets
 * a re-provisioned sandbox reuse the saved password after the user edits the
 * URL: the alias survives the URL change, so [secretFor] still resolves.
 *
 * Backed by Android Keystore via [MasterKey] (AES256-GCM). Values are the raw
 * layer-2 secret (the code-server password); nothing here is ever logged.
 *
 * Non-bricking lifecycle: construction never throws on the main thread and
 * never blocks `MainActivity.onCreate` on AndroidKeyStore IPC. Call [initialize]
 * on `Dispatchers.IO`; if AndroidKeyStore/Tink is corrupted, [state] becomes
 * [VaultState.Unavailable] so LOCAL/NONE/INTERACTIVE_SSO kernels remain usable
 * while offering explicit user-confirmed [resetVault] recovery.
 */
class SecretStore(
    context: Context,
    private val diagnostics: DiagLog? = null,
) : RecoverableSecretVault {

    private val appContext: Context = context.applicationContext
    private val initLock = Any()
    @Volatile private var prefs: SharedPreferences? = null
    private val _state = MutableStateFlow<VaultState>(VaultState.Loading)
    override val state: StateFlow<VaultState> = _state.asStateFlow()

    private fun openPreferences(): SharedPreferences = EncryptedSharedPreferences.create(
        appContext,
        FILE_NAME,
        MasterKey.Builder(appContext)
            .setKeyScheme(MasterKey.KeyScheme.AES256_GCM)
            .build(),
        EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
        EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM,
    )

    private fun ensurePreferences(): SharedPreferences? {
        prefs?.let { return it }
        if (_state.value is VaultState.Unavailable) return null
        return synchronized(initLock) {
            prefs?.let { return@synchronized it }
            if (_state.value is VaultState.Unavailable) return@synchronized null
            try {
                openPreferences().also {
                    prefs = it
                    _state.value = VaultState.Ready
                }
            } catch (error: Exception) {
                diagnostics?.exception("SecretStore", error)
                _state.value = VaultState.Unavailable(
                    error.javaClass.simpleName + (error.message?.let { ": $it" } ?: ""),
                )
                null
            }
        }
    }

    private fun requirePreferences(): SharedPreferences =
        ensurePreferences() ?: throw IOException(
            "Saved password vault is unavailable; reset saved passwords to recover.",
        )

    override suspend fun initialize() {
        withContext(Dispatchers.IO) { ensurePreferences() }
    }

    override suspend fun resetVault(): Boolean = withContext(Dispatchers.IO) {
        synchronized(initLock) {
            synchronized(FILE_LOCK) {
                prefs = null
                _state.value = VaultState.Loading
                try {
                    appContext.deleteSharedPreferences(FILE_NAME)
                } catch (error: Exception) {
                    diagnostics?.exception("SecretStoreReset", error)
                }
                try {
                    val keyStore = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
                    if (keyStore.containsAlias(MasterKey.DEFAULT_MASTER_KEY_ALIAS)) {
                        keyStore.deleteEntry(MasterKey.DEFAULT_MASTER_KEY_ALIAS)
                    }
                } catch (error: Exception) {
                    diagnostics?.exception("SecretStoreReset", error)
                }
                try {
                    prefs = openPreferences()
                    _state.value = VaultState.Ready
                    true
                } catch (error: Exception) {
                    diagnostics?.exception("SecretStoreReset", error)
                    _state.value = VaultState.Unavailable(
                        error.javaClass.simpleName + (error.message?.let { ": $it" } ?: ""),
                    )
                    false
                }
            }
        }
    }

    private val access = SerializedSecretVault(
        FILE_LOCK,
        read = { alias ->
            val store = ensurePreferences() ?: return@SerializedSecretVault null
            try {
                store.getString(key(alias), null)
            } catch (error: Exception) {
                diagnostics?.exception("SecretStoreRead", error)
                null
            }
        },
        write = { alias, secret ->
            val committed = requirePreferences().edit().putString(key(alias), secret).commit()
            if (!committed) throw IOException("Failed to persist credential")
        },
        remove = { alias ->
            val store = ensurePreferences() ?: return@SerializedSecretVault
            val committed = store.edit().remove(key(alias)).commit()
            if (!committed) throw IOException("Failed to remove credential")
        },
    )

    override fun secretFor(alias: String): String? = access.secretFor(alias)
    override fun putSecret(alias: String, secret: String) = access.putSecret(alias, secret)
    override fun removeSecret(alias: String) = access.removeSecret(alias)
    override fun compareAndSetSecret(alias: String, expected: String?, value: String?): Boolean =
        access.compareAndSetSecret(alias, expected, value)

    private fun key(alias: String) = "secret::$alias"

    private companion object {
        const val FILE_NAME = "tofu_secrets"
        const val ANDROID_KEYSTORE = "AndroidKeyStore"
        val FILE_LOCK = Any()
    }
}
