import Foundation

/// Cookie wire attributes shared by gateway parsing and the WebKit adapter.
/// Response URL validation belongs here; the browser remains the cookie store.
public struct TofuCookie: Equatable, Sendable {
    public let name: String
    public let value: String
    public let path: String
    public let expiresAtMs: Int64?
    public let secure: Bool
    public let httpOnly: Bool
    /// nil means host-only; an explicit Domain is never widened on injection.
    public let domain: String?
    public let sameSite: String?
    public var persistent: Bool { expiresAtMs != nil }

    public init(name: String, value: String, path: String, expiresAtMs: Int64?,
                secure: Bool, httpOnly: Bool, domain: String? = nil, sameSite: String? = nil) {
        self.name = name; self.value = value; self.path = path
        self.expiresAtMs = expiresAtMs; self.secure = secure; self.httpOnly = httpOnly
        self.domain = domain; self.sameSite = sameSite
    }

    public static func parse(_ header: String, nowMs: Int64 = currentTimeMs(), responseURL: URL? = nil) -> TofuCookie? {
        guard !header.unicodeScalars.contains(where: { $0.value < 32 || $0.value == 127 }) else { return nil }
        let parts = header.components(separatedBy: ";")
        guard let first = parts.first, let eq = first.firstIndex(of: "=") else { return nil }
        let name = first[..<eq].trimmingCharacters(in: .whitespaces)
        let value = first[first.index(after: eq)...].trimmingCharacters(in: .whitespaces)
        let separators = CharacterSet(charactersIn: "()<>@,;:\\\"/[]?={} \t")
        guard !name.isEmpty, name.unicodeScalars.allSatisfy({ $0.isASCII && !separators.contains($0) }) else { return nil }
        var attrs: [String: String] = [:]
        for attr in parts.dropFirst() {
            let pair = attr.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            let key = pair[0].trimmingCharacters(in: .whitespaces).lowercased()
            if !key.isEmpty { attrs[key] = pair.count > 1 ? pair[1].trimmingCharacters(in: .whitespaces) : "" }
        }
        let domain = attrs["domain"].map { $0.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: ".")) }
        if let domain {
            guard !domain.isEmpty, !domain.contains("/"), !domain.contains(":") else { return nil }
            if let host = responseURL?.host?.lowercased(), host != domain && !host.hasSuffix(".\(domain)") { return nil }
        }
        let requestPath = responseURL.map(CookieScope.requestPath) ?? "/"
        let defaultPath = requestPath.lastIndex(of: "/").map { String(requestPath[..<$0]) }.flatMap { $0.isEmpty ? nil : $0 } ?? "/"
        let path = attrs["path"].flatMap { $0.hasPrefix("/") ? $0 : nil } ?? defaultPath
        var expiry = attrs["expires"].flatMap(httpDate).map { Int64($0.timeIntervalSince1970 * 1000) }
        if let raw = attrs["max-age"], raw.range(of: #"^-?\d+$"#, options: .regularExpression) != nil {
            let maximum: Int64 = 253_402_300_799_000 // Browser date ceiling: year 9999, not a resource bound.
            let seconds = Int64(raw) ?? (raw.hasPrefix("-") ? Int64.min : Int64.max)
            if seconds <= 0 { expiry = 0 }
            else if nowMs >= maximum || seconds > (maximum - max(nowMs, 0)) / 1000 { expiry = maximum }
            else { expiry = nowMs + seconds * 1000 }
        }
        let sameSite = attrs["samesite"].flatMap { value in
            ["lax": "Lax", "strict": "Strict", "none": "None"][value.lowercased()]
        }
        return TofuCookie(name: name, value: value, path: path, expiresAtMs: expiry,
                          secure: attrs["secure"] != nil, httpOnly: attrs["httponly"] != nil,
                          domain: domain, sameSite: sameSite)
    }

    /// RFC 6265 §5.1.1 cookie-date parser, including dash-separated 4-digit
    /// years (`EEE, dd-MMM-yyyy HH:mm:ss zzz`, e.g. `Thu, 01-Jan-1970 00:00:00 GMT`)
    /// so logout/deletion cookies never parse as `nil` and get upgraded into
    /// 7-day persistent sessions.
    private static func httpDate(_ value: String) -> Date? {
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = TimeZone(identifier: "GMT")
        for format in [
            "EEE, dd MMM yyyy HH:mm:ss zzz",
            "EEE, d MMM yyyy HH:mm:ss zzz",
            "EEE, dd-MMM-yyyy HH:mm:ss zzz",
            "EEE, d-MMM-yyyy HH:mm:ss zzz",
            "EEEE, dd-MMM-yy HH:mm:ss zzz",
            "EEEE, dd-MMM-yyyy HH:mm:ss zzz",
            "EEE MMM d HH:mm:ss yyyy",
        ] {
            formatter.dateFormat = format
            if let date = formatter.date(from: trimmed) { return date }
        }
        return parseRfc6265CookieDate(trimmed)
    }

    private static let monthMap: [String: Int] = [
        "jan": 1, "feb": 2, "mar": 3, "apr": 4, "may": 5, "jun": 6,
        "jul": 7, "aug": 8, "sep": 9, "oct": 10, "nov": 11, "dec": 12,
    ]

    private static func parseRfc6265CookieDate(_ raw: String) -> Date? {
        // Delimiters per RFC 6265 §5.1.1: HTAB / SP / / - : ; etc. (keep ':' for HH:MM:SS)
        let delimiters = CharacterSet(charactersIn: " \t,;/-")
        let tokens = raw.components(separatedBy: delimiters).filter { !$0.isEmpty }
        var hour: Int?
        var minute: Int?
        var second: Int?
        var day: Int?
        var month: Int?
        var year: Int?

        for token in tokens {
            if hour == nil {
                let timeParts = token.split(separator: ":")
                if timeParts.count == 3,
                   let h = Int(timeParts[0]), let m = Int(timeParts[1]), let s = Int(timeParts[2]),
                   (0...23).contains(h), (0...59).contains(m), (0...59).contains(s) {
                    hour = h; minute = m; second = s
                    continue
                }
            }
            if day == nil, token.count <= 2, let d = Int(token), (1...31).contains(d) {
                day = d
                continue
            }
            if month == nil, token.count >= 3, let m = monthMap[String(token.prefix(3)).lowercased()] {
                month = m
                continue
            }
            if year == nil, (2...4).contains(token.count), let y = Int(token) {
                if (70...99).contains(y) { year = 1900 + y }
                else if (0...69).contains(y) { year = 2000 + y }
                else if y >= 1601 { year = y }
                continue
            }
        }
        guard let y = year, let mo = month, let d = day, let h = hour, let mi = minute, let s = second else {
            return nil
        }
        var comps = DateComponents()
        comps.calendar = Calendar(identifier: .gregorian)
        comps.timeZone = TimeZone(secondsFromGMT: 0)
        comps.year = y; comps.month = mo; comps.day = d
        comps.hour = h; comps.minute = mi; comps.second = s
        return comps.date
    }
}

public func currentTimeMs() -> Int64 { Int64(Date().timeIntervalSince1970 * 1000) }

/// Serialization preserves gateway attributes. Only the local code-server
/// session receives a bounded cold-start lifetime; IdP sessions keep theirs.
public enum CookieHeaders {
    public static let persistSeconds: Int64 = 7 * 24 * 60 * 60

    public static func toPersistentHeader(_ cookie: TofuCookie, nowMs: Int64 = currentTimeMs()) -> String {
        var header = "\(cookie.name)=\(cookie.value); Path=\(cookie.path)"
        if let domain = cookie.domain { header += "; Domain=\(domain)" }
        if let expiry = cookie.expiresAtMs {
            header += "; Max-Age=\(max(0, expiry / 1000 - nowMs / 1000))"
        } else if cookie.name == SessionManager.sessionCookieName {
            header += "; Max-Age=\(persistSeconds)"
        }
        if cookie.secure { header += "; Secure" }
        if cookie.httpOnly { header += "; HttpOnly" }
        if let sameSite = cookie.sameSite { header += "; SameSite=\(sameSite)" }
        return header
    }

    /// URLSession may combine repeated Set-Cookie fields into one comma-joined
    /// string. Split only at an unquoted comma outside `Expires=` that begins a
    /// new cookie-pair after cookie attributes or a standalone pair, never
    /// splitting inside quoted cookie values containing `,key=val` or inside
    /// an HTTP date (`Wed, 28 Oct ...`).
    public static func individualHeaders(_ values: [String]) -> [String] {
        values.flatMap { splitCombinedSetCookie($0) }
    }

    private static let tokenChars = CharacterSet(charactersIn: "!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz")

    private static func splitCombinedSetCookie(_ raw: String) -> [String] {
        let chars = Array(raw)
        let n = chars.count
        var result: [String] = []
        var segmentStart = 0
        var inQuotes = false
        var seenSemicolon = false
        var inExpiresAttr = false
        var i = 0

        while i < n {
            let ch = chars[i]
            if ch == "\"" {
                inQuotes.toggle()
                i += 1
                continue
            }
            if !inQuotes {
                if ch == ";" {
                    seenSemicolon = true
                    inExpiresAttr = false
                    var j = i + 1
                    while j < n && (chars[j] == " " || chars[j] == "\t") { j += 1 }
                    if j + 8 <= n {
                        let attr = String(chars[j..<(j + 8)]).lowercased()
                        if attr == "expires=" { inExpiresAttr = true }
                    }
                    i += 1
                    continue
                }
                if ch == "," {
                    if inExpiresAttr {
                        // A comma inside `Expires=Wed, 28 Oct ...` belongs to the date;
                        // once passed, another comma after the date starts the next cookie.
                        inExpiresAttr = false
                        i += 1
                        continue
                    }
                    if looksLikeNextCookiePair(chars, afterComma: i, seenSemicolon: seenSemicolon) {
                        let part = String(chars[segmentStart..<i]).trimmingCharacters(in: .whitespaces)
                        if !part.isEmpty { result.append(part) }
                        var nextStart = i + 1
                        while nextStart < n && (chars[nextStart] == " " || chars[nextStart] == "\t") {
                            nextStart += 1
                        }
                        segmentStart = nextStart
                        seenSemicolon = false
                        inExpiresAttr = false
                        i = nextStart
                        continue
                    }
                }
            }
            i += 1
        }
        let tail = String(chars[segmentStart..<n]).trimmingCharacters(in: .whitespaces)
        if !tail.isEmpty { result.append(tail) }
        return result.isEmpty ? [raw] : result
    }

    /// True if the characters following a comma form a valid `<cookie-name>=`
    /// pair. When no `;` attribute has been seen yet in the current cookie,
    /// require either whitespace after the comma (HTTP header combining uses
    /// `", "`) or a subsequent `;` attribute so unquoted `,k=v` inside a single
    /// cookie value (e.g. `prefs=a=1,b=2; Path=/`) is preserved intact.
    private static func looksLikeNextCookiePair(_ chars: [Character], afterComma commaIdx: Int, seenSemicolon: Bool) -> Bool {
        let n = chars.count
        var j = commaIdx + 1
        let hasSpaceAfterComma = j < n && (chars[j] == " " || chars[j] == "\t")
        while j < n && (chars[j] == " " || chars[j] == "\t") { j += 1 }
        let nameStart = j
        while j < n {
            let c = chars[j]
            if c == "=" { break }
            guard c.unicodeScalars.allSatisfy({ tokenChars.contains($0) }) else { return false }
            j += 1
        }
        guard j > nameStart && j < n && chars[j] == "=" else { return false }
        if seenSemicolon { return true }
        // Before any `;` attribute, only split if RFC 7230 combined-header `, ` spacing is present.
        return hasSpaceAfterComma
    }
}
