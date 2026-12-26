import Foundation

/// Browser cookie request matching shared by the WebKit adapter and portable
/// specifications. Ports do not scope cookies; scheme, host, path and expiry do.
enum CookieScope {
    private static func normalizeHost(_ raw: String) -> String {
        raw.lowercased()
            .trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
            .trimmingCharacters(in: CharacterSet(charactersIn: "."))
    }

    static func matches(domain: String, hostOnly: Bool, path: String, secure: Bool,
                        expires: Date?, url: URL, now: Date = Date()) -> Bool {
        guard let rawHost = url.host, expires.map({ $0 > now }) ?? true,
              !secure || url.scheme?.lowercased() == "https" else { return false }
        let host = normalizeHost(rawHost)
        let domain = normalizeHost(domain)
        guard !host.isEmpty, !domain.isEmpty,
              host == domain || (!hostOnly && host.hasSuffix(".\(domain)")) else { return false }
        return pathMatches(cookiePath: path, requestPath: requestPath(url))
    }

    static func pathMatches(cookiePath: String, requestPath: String) -> Bool {
        requestPath == cookiePath || (requestPath.hasPrefix(cookiePath) &&
            (cookiePath.hasSuffix("/") || requestPath.dropFirst(cookiePath.count).hasPrefix("/")))
    }

    static func belongsToProfile(domain: String, path: String, appURL: URL) -> Bool {
        guard let rawHost = appURL.host else { return false }
        return normalizeHost(domain) == normalizeHost(rawHost) &&
            pathMatches(cookiePath: path, requestPath: requestPath(appURL))
    }

    static func requestPath(_ url: URL) -> String {
        let path = URLComponents(url: url, resolvingAgainstBaseURL: true)?.percentEncodedPath ?? ""
        return path.isEmpty ? "/" : path
    }
}
