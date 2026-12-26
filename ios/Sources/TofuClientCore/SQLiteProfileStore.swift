import Foundation
#if canImport(SQLite3)
import SQLite3
#else
import CSQLite
#endif

/// Store-layer failure.
public enum TofuStoreError: Error, Equatable, Sendable {
    case openFailed(String)
    case execFailed(String)
}

/// SQLite-backed profile store — the port of Android's Room ProfileDatabase:
/// table `servers` with WAL mode, busy_timeout, UNIQUE(alias), checked
/// sqlite3_prepare_v2/sqlite3_step writes, and lock-protected observation hook.
public final class SQLiteProfileStore: ProfileStore, @unchecked Sendable {

    private static let columns =
        "id, alias, instanceUuid, baseUrl, authType, cookieHost, lastUsedAt, projectPath"
    private static let transient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

    private var db: OpaquePointer?
    private let lock = NSLock()
    private var _onDidChange: (@Sendable () -> Void)?
    private var _lastWriteError: TofuStoreError?

    /// App-layer hook invoked after any committed mutation, protected by `lock`.
    public var onDidChange: (@Sendable () -> Void)? {
        get { lock.lock(); defer { lock.unlock() }; return _onDidChange }
        set { lock.lock(); defer { lock.unlock() }; _onDidChange = newValue }
    }

    /// Last SQLite write failure observed on this store, if any.
    public var lastWriteError: TofuStoreError? {
        lock.lock(); defer { lock.unlock() }; return _lastWriteError
    }

    public init(path: String) throws {
        if sqlite3_open(path, &db) != SQLITE_OK {
            let message = db.flatMap { String(cString: sqlite3_errmsg($0)) } ?? "unknown"
            sqlite3_close(db)
            db = nil
            throw TofuStoreError.openFailed(message)
        }
        try exec("PRAGMA busy_timeout = 5000")
        if path != ":memory:" {
            try exec("PRAGMA journal_mode = WAL")
        }
        try exec("""
            CREATE TABLE IF NOT EXISTS servers(
                id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
                alias TEXT NOT NULL,
                instanceUuid TEXT,
                baseUrl TEXT NOT NULL,
                authType TEXT NOT NULL,
                cookieHost TEXT,
                lastUsedAt INTEGER NOT NULL,
                projectPath TEXT
            )
            """)
        // MIGRATION_1_2: databases created at schema version 1 lack the
        // supervisor's project path column.
        if !hasColumn("projectPath", inTable: "servers") {
            try exec("ALTER TABLE servers ADD COLUMN projectPath TEXT")
        }
        // Deduplicate any pre-existing legacy rows with duplicate alias
        // (keeping the most recently used row) before enforcing UNIQUE(alias).
        try exec("""
            DELETE FROM servers
            WHERE id NOT IN (
                SELECT id FROM (
                    SELECT id FROM servers s1
                    WHERE NOT EXISTS (
                        SELECT 1 FROM servers s2
                        WHERE s2.alias = s1.alias
                          AND (s2.lastUsedAt > s1.lastUsedAt OR (s2.lastUsedAt = s1.lastUsedAt AND s2.id > s1.id))
                    )
                )
            )
            """)
        try exec("CREATE UNIQUE INDEX IF NOT EXISTS idx_servers_alias ON servers(alias)")
    }

    deinit { sqlite3_close(db) }

    // MARK: - ProfileStore (sync bodies satisfy the async requirements)

    public func getAllOnce() -> [Profile] {
        lock.lock()
        defer { lock.unlock() }
        return readRows(
            "SELECT \(Self.columns) FROM servers ORDER BY lastUsedAt DESC"
        )
    }

    public func getById(_ id: Int64) -> Profile? {
        lock.lock()
        defer { lock.unlock() }
        return readRows("SELECT \(Self.columns) FROM servers WHERE id = ?") { stmt in
            sqlite3_bind_int64(stmt, 1, id)
        }.first
    }

    public func getByAlias(_ alias: String) -> Profile? {
        lock.lock()
        defer { lock.unlock() }
        return readRows("SELECT \(Self.columns) FROM servers WHERE alias = ?") { stmt in
            self.bindText(stmt, 1, alias)
        }.first
    }

    /// Checked insert throwing `TofuStoreError` on any SQLite failure.
    @discardableResult
    public func insertChecked(_ profile: Profile) throws -> Int64 {
        lock.lock()
        var stmt: OpaquePointer?
        let sql = """
            INSERT INTO servers(alias, instanceUuid, baseUrl, authType, cookieHost, lastUsedAt, projectPath)
            VALUES(?, ?, ?, ?, ?, ?, ?)
            """
        let prepRc = sqlite3_prepare_v2(db, sql, -1, &stmt, nil)
        guard prepRc == SQLITE_OK else {
            let err = TofuStoreError.execFailed(currentErrorMessage())
            _lastWriteError = err
            sqlite3_finalize(stmt)
            lock.unlock()
            throw err
        }
        bindText(stmt, 1, profile.alias)
        bindText(stmt, 2, profile.instanceUuid)
        bindText(stmt, 3, profile.baseUrl)
        bindText(stmt, 4, profile.authType.rawValue)
        bindText(stmt, 5, profile.cookieHost)
        sqlite3_bind_int64(stmt, 6, profile.lastUsedAt)
        bindText(stmt, 7, profile.projectPath)
        let stepRc = sqlite3_step(stmt)
        sqlite3_finalize(stmt)
        guard stepRc == SQLITE_DONE else {
            let err = TofuStoreError.execFailed(currentErrorMessage())
            _lastWriteError = err
            lock.unlock()
            throw err
        }
        _lastWriteError = nil
        let id = sqlite3_last_insert_rowid(db)
        lock.unlock()
        notify()
        return id
    }

    @discardableResult
    public func insert(_ profile: Profile) -> Int64 {
        (try? insertChecked(profile)) ?? -1
    }

    /// Checked update throwing `TofuStoreError` on any SQLite failure.
    public func updateChecked(_ profile: Profile) throws {
        lock.lock()
        var stmt: OpaquePointer?
        let sql = """
            UPDATE servers SET alias=?, instanceUuid=?, baseUrl=?, authType=?,
                cookieHost=?, lastUsedAt=?, projectPath=? WHERE id=?
            """
        let prepRc = sqlite3_prepare_v2(db, sql, -1, &stmt, nil)
        guard prepRc == SQLITE_OK else {
            let err = TofuStoreError.execFailed(currentErrorMessage())
            _lastWriteError = err
            sqlite3_finalize(stmt)
            lock.unlock()
            throw err
        }
        bindText(stmt, 1, profile.alias)
        bindText(stmt, 2, profile.instanceUuid)
        bindText(stmt, 3, profile.baseUrl)
        bindText(stmt, 4, profile.authType.rawValue)
        bindText(stmt, 5, profile.cookieHost)
        sqlite3_bind_int64(stmt, 6, profile.lastUsedAt)
        bindText(stmt, 7, profile.projectPath)
        sqlite3_bind_int64(stmt, 8, profile.id)
        let stepRc = sqlite3_step(stmt)
        let changed = sqlite3_changes(db)
        sqlite3_finalize(stmt)
        guard stepRc == SQLITE_DONE else {
            let err = TofuStoreError.execFailed(currentErrorMessage())
            _lastWriteError = err
            lock.unlock()
            throw err
        }
        _lastWriteError = nil
        lock.unlock()
        if changed > 0 { notify() }
    }

    public func update(_ profile: Profile) {
        try? updateChecked(profile)
    }

    public func deleteById(_ id: Int64) {
        _ = mutate("DELETE FROM servers WHERE id = ?") { stmt in
            sqlite3_bind_int64(stmt, 1, id)
        }
    }

    public func touchLastUsed(_ id: Int64, _ at: Int64) {
        _ = mutate("UPDATE servers SET lastUsedAt = ? WHERE id = ?") { stmt in
            sqlite3_bind_int64(stmt, 1, at)
            sqlite3_bind_int64(stmt, 2, id)
        }
    }

    public func setCookieHostIfCurrent(_ profile: Profile, _ host: String) -> Bool {
        lock.lock()
        var stmt: OpaquePointer?
        guard !Task.isCancelled else { lock.unlock(); return false }
        var matched = false
        let sql = "UPDATE servers SET cookieHost = ? WHERE id = ? AND baseUrl = ? AND alias = ? AND authType = ?"
        if sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK {
            bindText(stmt, 1, host)
            sqlite3_bind_int64(stmt, 2, profile.id)
            bindText(stmt, 3, profile.baseUrl)
            bindText(stmt, 4, profile.alias)
            bindText(stmt, 5, profile.authType.rawValue)
            let stepRc = sqlite3_step(stmt)
            if stepRc == SQLITE_DONE {
                _lastWriteError = nil
                matched = sqlite3_changes(db) == 1
            } else {
                _lastWriteError = .execFailed(currentErrorMessage())
            }
        } else {
            _lastWriteError = .execFailed(currentErrorMessage())
        }
        sqlite3_finalize(stmt)
        lock.unlock()
        if matched { notify() }
        return matched
    }

    // MARK: - internals

    @discardableResult
    private func mutate(_ sql: String, bind: (OpaquePointer?) -> Void) -> Bool {
        lock.lock()
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK else {
            _lastWriteError = .execFailed(currentErrorMessage())
            sqlite3_finalize(stmt)
            lock.unlock()
            return false
        }
        bind(stmt)
        let stepRc = sqlite3_step(stmt)
        let changed = sqlite3_changes(db)
        sqlite3_finalize(stmt)
        guard stepRc == SQLITE_DONE else {
            _lastWriteError = .execFailed(currentErrorMessage())
            lock.unlock()
            return false
        }
        _lastWriteError = nil
        lock.unlock()
        if changed > 0 { notify() }
        return true
    }

    private func currentErrorMessage() -> String {
        db.flatMap { String(cString: sqlite3_errmsg($0)) } ?? "sqlite error"
    }

    private func readRows(
        _ sql: String,
        bind: ((OpaquePointer?) -> Void)? = nil
    ) -> [Profile] {
        var stmt: OpaquePointer?
        defer { sqlite3_finalize(stmt) }
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK else { return [] }
        bind?(stmt)
        var rows: [Profile] = []
        while sqlite3_step(stmt) == SQLITE_ROW {
            rows.append(Profile(
                id: sqlite3_column_int64(stmt, 0),
                alias: text(stmt, 1) ?? "",
                instanceUuid: text(stmt, 2),
                baseUrl: text(stmt, 3) ?? "",
                authType: AuthType(rawValue: text(stmt, 4) ?? "") ?? .none,
                cookieHost: text(stmt, 5),
                lastUsedAt: sqlite3_column_int64(stmt, 6),
                projectPath: text(stmt, 7)
            ))
        }
        return rows
    }

    private func exec(_ sql: String) throws {
        if sqlite3_exec(db, sql, nil, nil, nil) != SQLITE_OK {
            throw TofuStoreError.execFailed(String(cString: sqlite3_errmsg(db)))
        }
    }

    private func hasColumn(_ name: String, inTable table: String) -> Bool {
        var stmt: OpaquePointer?
        defer { sqlite3_finalize(stmt) }
        guard sqlite3_prepare_v2(db, "PRAGMA table_info(\(table))", -1, &stmt, nil) == SQLITE_OK
        else { return false }
        while sqlite3_step(stmt) == SQLITE_ROW {
            if let c = sqlite3_column_text(stmt, 1), String(cString: c) == name { return true }
        }
        return false
    }

    private func bindText(_ stmt: OpaquePointer?, _ index: Int32, _ value: String?) {
        if let value {
            sqlite3_bind_text(stmt, index, (value as NSString).utf8String, -1, Self.transient)
        } else {
            sqlite3_bind_null(stmt, index)
        }
    }

    private func text(_ stmt: OpaquePointer?, _ index: Int32) -> String? {
        guard sqlite3_column_type(stmt, index) != SQLITE_NULL,
              let c = sqlite3_column_text(stmt, index) else { return nil }
        return String(cString: c)
    }

    private func notify() {
        lock.lock()
        let handler = _onDidChange
        lock.unlock()
        guard let handler else { return }
        DispatchQueue.main.async { handler() }
    }
}
