import Foundation

/// Native bridge admission: only the configured HTTP origin's main frame AND
/// (when a page URL is supplied) the configured base-path prefix, preventing
/// sibling proxy apps on the same code-server origin from accessing native
/// bridges or media permissions. Mirrors Android's `TrustedWebBridge.kt`.
public enum TrustedWebBridge {
    public static func allows(
        serverURL: String,
        scheme: String,
        host: String,
        port: Int,
        isMainFrame: Bool
    ) -> Bool {
        guard isMainFrame, let server = ServerUrl.parse(serverURL) else { return false }
        let scheme = scheme.lowercased()
        let actualPort = port == 0 ? (scheme == "https" ? 443 : 80) : port
        return scheme == server.scheme &&
            host.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]")) == server.host &&
            actualPort == (server.components.port ?? (server.scheme == "https" ? 443 : 80))
    }

    /// Origin + main-frame + base-path prefix check for native WebView bridges
    /// (`tofuNative`, `tofuDiag`) and media capture permissions.
    public static func allowsPage(
        serverURL: String,
        pageURL: URL?,
        scheme: String,
        host: String,
        port: Int,
        isMainFrame: Bool
    ) -> Bool {
        guard allows(serverURL: serverURL, scheme: scheme, host: host, port: port, isMainFrame: isMainFrame),
              let pageURL,
              let server = ServerUrl.parse(serverURL),
              let page = ServerUrl.parseNavigation(pageURL.absoluteString),
              server.sameOrigin(pageURL) else { return false }
        return pathMatchesBase(basePath: server.components.percentEncodedPath, pagePath: page.components.percentEncodedPath)
    }

    public static func allowsURL(
        _ url: URL?,
        serverURL: String,
        isMainFrame: Bool,
        requireBasePath: Bool = false
    ) -> Bool {
        guard let url, let parsed = ServerUrl.parseNavigation(url.absoluteString) else { return false }
        if requireBasePath {
            return allowsPage(
                serverURL: serverURL, pageURL: url, scheme: parsed.scheme,
                host: parsed.host, port: parsed.components.port ?? 0, isMainFrame: isMainFrame
            )
        }
        return allows(
            serverURL: serverURL, scheme: parsed.scheme, host: parsed.host,
            port: parsed.components.port ?? 0, isMainFrame: isMainFrame
        )
    }

    /// Normalized base path without trailing slash (`""` for root `/`) for
    /// guarding injected document-start bridge scripts.
    public static func normalizedBasePath(for serverURL: String) -> String? {
        guard let server = ServerUrl.parse(serverURL) else { return nil }
        return trimTrailingSlashes(server.components.percentEncodedPath)
    }

    private static func pathMatchesBase(basePath: String, pagePath: String) -> Bool {
        let base = trimTrailingSlashes(basePath)
        let page = trimTrailingSlashes(pagePath)
        if base.isEmpty { return true }
        return page == base || page.hasPrefix(base + "/")
    }

    private static func trimTrailingSlashes(_ path: String) -> String {
        var result = path
        while result.hasSuffix("/") { result.removeLast() }
        return result
    }
}
