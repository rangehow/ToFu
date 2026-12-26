import Foundation

/// Orchestrates every profile mutation the UI triggers, over the same seams
/// ``SessionManager`` uses (so it is unit-testable with fakes). Keeps the
/// SwiftUI layer thin: the UI validates via ``ProfileForm``, then calls one of
/// these. Port of SessionController.kt.
///
/// Ordering invariants that matter for correctness:
///  - ADD: store the secret BEFORE login (login reads it via the vault).
///  - EDIT with a URL origin change: delegate to
///    ``SessionManager/updateUrlAndReauth`` so the dead host's Domain-pinned
///    jar is purged before re-login.
///  - DELETE: remove the secret AND the row (never orphan a credential).
///  - EDIT/RENAME: reconcile alias-keyed secrets only after the intended row
///    is committed, before login, even when cancellation arrives in the write.
public final class SessionController: Sendable {

    public enum AddResult: Sendable {
        case added(profile: Profile, login: LoginResult)
        case duplicateAlias
        case invalidInput(message: String)
    }

    /// The login outcome plus the row as it was actually written to / read
    /// from the store. The UI navigates with `persisted`, never with a locally
    /// reconstructed or list-rendered copy.
    public struct ProfileResult: Sendable {
        public let login: LoginResult
        public let persisted: Profile

        public init(login: LoginResult, persisted: Profile) {
            self.login = login
            self.persisted = persisted
        }
    }

    private let store: ProfileStore
    private let secrets: SecretStore
    private let session: SessionManager
    private let clock: @Sendable () -> Int64
    private let mutationLock = AsyncMutationLock()

    public init(
        store: ProfileStore,
        secrets: SecretStore,
        session: SessionManager,
        clock: @escaping @Sendable () -> Int64 = { currentTimeMs() }
    ) {
        self.store = store
        self.secrets = secrets
        self.session = session
        self.clock = clock
    }

    private func withMutationLock<T>(_ operation: () async -> T) async -> T {
        await mutationLock.lock()
        let result = await operation()
        await mutationLock.unlock()
        return result
    }

    /// Reuse a password only within the same HTTP origin and code-server
    /// prefix. Sibling proxy ports may share a gateway; separate deployments
    /// on another scheme, network port or prefix do not share credentials.
    public func findSharedSecret(_ baseUrl: String, excludeAlias: String? = nil) async -> String? {
        guard !Task.isCancelled, let server = ServerUrl.parse(baseUrl) else { return nil }
        let profiles = await store.getAllOnce()
        guard !Task.isCancelled else { return nil }
        for profile in profiles {
            guard !Task.isCancelled else { return nil }
            if profile.alias == excludeAlias { continue }
            guard let candidate = ServerUrl.parse(profile.baseUrl), candidate.origin == server.origin,
                  candidate.codeServerRootPath == server.codeServerRootPath, profile.authType == .codeServerPassword else { continue }
            if let secret = secrets.secretFor(profile.alias), !secret.isEmpty { return secret }
        }
        return nil
    }

    /// Add a new server, commit its SQLite row first (never orphaning a
    /// Keychain secret on failure/cancellation), store its secret, then
    /// attempt the first login.
    public func addProfile(
        alias: String,
        baseUrl: String,
        authType: AuthType,
        secret: String,
        projectPath: String? = nil
    ) async -> AddResult {
        let a = alias.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !a.isEmpty, ServerUrl.parse(baseUrl) != nil else {
            return .invalidInput(message: "Use a named, credential-free http(s) server URL")
        }
        let persisted: Result<Profile, AddResult> = await withMutationLock {
            guard !Task.isCancelled else { return .failure(.invalidInput(message: "Save cancelled")) }
            if await store.getByAlias(a) != nil { return .failure(.duplicateAlias) }
            guard !Task.isCancelled else { return .failure(.invalidInput(message: "Save cancelled")) }
            let effectiveSecret: String
            if authType == .codeServerPassword {
                effectiveSecret = secret.isEmpty
                    ? (await findSharedSecret(baseUrl, excludeAlias: a) ?? "")
                    : secret
                guard !Task.isCancelled else { return .failure(.invalidInput(message: "Save cancelled")) }
            } else {
                effectiveSecret = ""
            }
            let profile = ProfileForm.toProfile(
                id: 0, alias: a, baseUrl: baseUrl, authType: authType,
                lastUsedAt: clock(), projectPath: projectPath
            )
            let id = await store.insert(profile)
            guard id > 0 else {
                return .failure(.invalidInput(message: "Could not save this server to storage."))
            }
            if authType == .codeServerPassword, !effectiveSecret.isEmpty {
                secrets.putSecret(effectiveSecret, for: a)
            }
            var saved = profile
            saved.id = id
            return .success(saved)
        }
        switch persisted {
        case .failure(let early):
            return early
        case .success(let saved):
            // Nonthrowing persistence may finish after Cancel. Keep the committed
            // row/vault coherent, but never start a new sign-in for that intent.
            guard !Task.isCancelled else {
                return .added(profile: saved, login: .error(message: "Save cancelled after persistence"))
            }
            let result = await session.login(saved)
            return .added(profile: saved, login: result)
        }
    }

    /// Edit an existing profile. Handles four cases in one entry point:
    ///  - rename (alias change) → move the secret key,
    ///  - new secret provided → overwrite it,
    ///  - switching away from password auth → clear stored secret,
    ///  - URL origin change → purge + re-login (via updateUrlAndReauth),
    ///  - metadata-only edit → preserve cookieHost so supervisor stays signed in.
    public func editProfile(
        current: Profile,
        newAlias: String,
        newUrl: String,
        newAuthType: AuthType,
        newSecret: String,
        newProjectPath: String? = nil
    ) async -> ProfileResult {
        let a = newAlias.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !a.isEmpty, let newServer = ServerUrl.parse(newUrl) else {
            return ProfileResult(login: .error(message: "Use a named, credential-free http(s) server URL"), persisted: current)
        }
        let persistedResult: ProfileResult? = await withMutationLock {
            guard !Task.isCancelled else {
                return ProfileResult(login: .error(message: "Save cancelled"), persisted: current)
            }
            if let owner = await store.getByAlias(a), owner.id != current.id {
                return ProfileResult(login: .error(message: "A server with this name already exists"), persisted: current)
            }
            guard !Task.isCancelled else {
                return ProfileResult(login: .error(message: "Save cancelled"), persisted: current)
            }
            let oldSecret = secrets.secretFor(current.alias)
            let targetSecret = a == current.alias ? oldSecret : secrets.secretFor(a)
            let existingSecret = oldSecret ?? targetSecret
            let shared = newAuthType == .codeServerPassword && newSecret.isEmpty && (existingSecret ?? "").isEmpty
                ? await findSharedSecret(newServer.raw, excludeAlias: a) : nil
            guard !Task.isCancelled else {
                return ProfileResult(login: .error(message: "Save cancelled"), persisted: current)
            }
            let ppRaw = newProjectPath?.trimmingCharacters(in: .whitespacesAndNewlines)
            let pp = (ppRaw?.isEmpty == false) ? ppRaw : nil

            // Prepare, but do not mutate the vault before the row commits.
            // Switching away from password auth with a blank secret clears the
            // stored credential instead of leaving it orphaned in Keychain.
            let effectiveSecret: String?
            if newAuthType != .codeServerPassword && newSecret.isEmpty {
                effectiveSecret = nil
            } else if !newSecret.isEmpty {
                effectiveSecret = newSecret
            } else {
                effectiveSecret = (existingSecret ?? "").isEmpty ? (shared ?? existingSecret) : existingSecret
            }
            let reconcile: @Sendable (Profile) -> Bool = { [secrets] _ in
                secrets.applyProfileEdit(from: current.alias, to: a,
                    expectedOldSecret: oldSecret, expectedNewSecret: targetSecret, secret: effectiveSecret)
            }

            // Legacy sanitization is an explicit edit projection, never a saved
            // auth migration. Retain the old safe authority for cookie purging.
            let oldUrl = ServerUrl.sanitizeForStorage(current.baseUrl)
            let oldOrigin = oldUrl.flatMap { ServerUrl.parse($0)?.origin }
            let newOrigin = newServer.origin
            var base = current
            if let oldUrl { base.baseUrl = oldUrl }
            base.alias = a
            base.authType = newAuthType
            base.projectPath = pp

            if let oldOrigin, oldOrigin != newOrigin {
                let reauth = await session.updateUrlAndReauth(base, newUrl: newServer.raw, onPersisted: reconcile)
                return ProfileResult(login: reauth.login, persisted: reauth.persisted)
            }
            var updated = ProfileForm.toProfile(
                id: current.id, alias: a, baseUrl: newServer.raw, authType: newAuthType,
                lastUsedAt: current.lastUsedAt, projectPath: pp
            )
            // Metadata-only edits (alias / projectPath) keep cookieHost intact so
            // signed-in SSO / managed servers are not falsely marked signed out.
            if current.baseUrl == newServer.raw && current.authType == newAuthType {
                updated.cookieHost = current.cookieHost
            }
            let saved = await session.persistEditAndLogin(updated, previous: current, onPersisted: reconcile)
            return ProfileResult(login: saved.login, persisted: saved.persisted)
        }
        return persistedResult ?? ProfileResult(login: .error(message: "Edit failed"), persisted: current)
    }

    /// Activate a profile (make it current): bump recency, then log in.
    ///
    /// [profile] comes from the rendered list, which lags any write not yet
    /// re-emitted. Two consequences, both fixed here:
    ///  - the recency bump is a TARGETED write, so it cannot reinstate stale
    ///    columns;
    ///  - the row is RE-READ before login, so the handshake and every
    ///    downstream decision see the store's truth rather than what the
    ///    screen happened to be showing.
    ///
    /// Returns the row actually used, so the caller navigates with that.
    public func activate(_ profile: Profile) async -> ProfileResult {
        guard !Task.isCancelled else {
            return ProfileResult(login: .error(message: "Open cancelled"), persisted: profile)
        }
        guard await store.getById(profile.id) != nil else {
            return ProfileResult(login: .error(message: "This server was deleted. Return to the list."), persisted: profile)
        }
        guard !Task.isCancelled else {
            return ProfileResult(login: .error(message: "Open cancelled"), persisted: profile)
        }
        await store.touchLastUsed(profile.id, clock())
        guard let current = await store.getById(profile.id) else {
            return ProfileResult(login: .error(message: "This server was deleted. Return to the list."), persisted: profile)
        }
        guard !Task.isCancelled else {
            return ProfileResult(login: .error(message: "Open cancelled"), persisted: current)
        }
        return ProfileResult(login: await session.login(current), persisted: current)
    }

    /// Delete a profile row first, then remove its stored secret only once the
    /// row is confirmed gone and no other row shares that alias.
    public func deleteProfile(_ profile: Profile) async {
        await withMutationLock {
            guard !Task.isCancelled else { return }
            await store.deleteById(profile.id)
            guard await store.getById(profile.id) == nil else { return }
            if await store.getByAlias(profile.alias) == nil {
                secrets.removeSecret(profile.alias)
            }
        }
    }
}

/// FIFO async mutex serializing SQLite + Keychain profile mutations.
private actor AsyncMutationLock {
    private var locked = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    func lock() async {
        if !locked {
            locked = true
            return
        }
        await withCheckedContinuation { continuation in
            waiters.append(continuation)
        }
    }

    func unlock() {
        if !waiters.isEmpty {
            waiters.removeFirst().resume()
        } else {
            locked = false
        }
    }
}
