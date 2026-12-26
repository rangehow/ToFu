#if canImport(WebKit)
import Foundation
import WebKit

/// WebKit owns cookie persistence. Every `WKWebsiteDataStore` and
/// `WKHTTPCookieStore` interaction is explicitly isolated to `@MainActor`
/// so background concurrency tasks never violate WebKit's main-thread contract.
public final class WebKitCookieSink: CookieSink, @unchecked Sendable {
    private let explicitDataStore: WKWebsiteDataStore?

    public init(dataStore: WKWebsiteDataStore? = nil) {
        self.explicitDataStore = dataStore
    }

    @MainActor
    private func resolvedDataStore() -> WKWebsiteDataStore {
        explicitDataStore ?? WKWebsiteDataStore.default()
    }

    public func inject(origin: String, cookies: [TofuCookie]) async {
        guard let url = URL(string: origin) else { return }
        let nowMs = currentTimeMs()
        let toDelete = cookies.filter { ($0.expiresAtMs ?? Int64.max) <= nowMs }
        let toSet = cookies.filter { ($0.expiresAtMs ?? Int64.max) > nowMs }
        let httpCookiesToSet = BrowserCookies.make(toSet, responseURL: url)
        let httpCookiesToDelete = BrowserCookies.make(toDelete, responseURL: url)
        await injectOnMainActor(toSet: httpCookiesToSet, toDelete: httpCookiesToDelete)
    }

    @MainActor
    private func injectOnMainActor(toSet: [HTTPCookie], toDelete: [HTTPCookie]) async {
        let cookieStore = resolvedDataStore().httpCookieStore
        for cookie in toDelete {
            guard !Task.isCancelled else { return }
            await cookieStore.deleteCookie(cookie)
        }
        for cookie in toSet {
            guard !Task.isCancelled else { return }
            await cookieStore.setCookie(cookie)
        }
    }

    public func cookieHeader(_ target: String) async -> String? {
        guard let url = URL(string: target) else { return nil }
        let all = await fetchAllCookies()
        return BrowserCookies.header(all, requestURL: url)
    }

    public func purgeOrigin(_ origin: String, appURL: String) async {
        guard let url = URL(string: appURL), let rawHost = url.host else { return }
        let normalizedHost = rawHost.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        await purgeOriginOnMainActor(url: url, normalizedHost: normalizedHost)
    }

    @MainActor
    private func fetchAllCookies() async -> [HTTPCookie] {
        await resolvedDataStore().httpCookieStore.allCookies()
    }

    @MainActor
    private func purgeOriginOnMainActor(url: URL, normalizedHost: String) async {
        let dataStore = resolvedDataStore()
        let cookieStore = dataStore.httpCookieStore
        let all = await cookieStore.allCookies()
        for cookie in all where CookieScope.belongsToProfile(domain: cookie.domain, path: cookie.path, appURL: url) {
            await cookieStore.deleteCookie(cookie)
        }
        // Public WebKit records expose displayName, not scheme/port. Remove
        // only records naming this exact host; never broaden to its parent.
        let types = WKWebsiteDataStore.allWebsiteDataTypes().subtracting([WKWebsiteDataTypeCookies])
        let records = await dataStore.dataRecords(ofTypes: types)
        let stale = records.filter {
            $0.displayName.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]")) == normalizedHost
        }
        if !stale.isEmpty {
            await dataStore.removeData(ofTypes: types, for: stale)
        }
    }
}
#endif
