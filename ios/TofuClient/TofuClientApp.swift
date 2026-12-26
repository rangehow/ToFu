import SwiftUI
import TofuClientCore

/// App entry point — the MainActivity analogue. Builds one shared dependency
/// graph (SQLite store + Keychain + WebKit cookie sink + shared TLS trust
/// store + URLSession transport + SupervisorClient + SessionManager +
/// SessionController) and hands it to one ``AppViewModel``.
@main
struct TofuClientApp: App {

    @StateObject private var model: AppViewModel

    init() {
        let opened = SQLiteProfileStore.openDefault()
        let secrets = KeychainSecretStore()
        // Resolve WKWebsiteDataStore.default() lazily on @MainActor inside
        // WebKitCookieSink so the sink and every WKWebView share the same jar.
        let cookies = WebKitCookieSink()
        let trustStore = SessionTrustStore()
        let http = URLSessionHTTPClient(trustStore: trustStore)
        let supervisorClient = SupervisorClient(
            http: http,
            cookieProvider: { await cookies.cookieHeader($0) }
        )
        let session = SessionManager(
            store: opened.store,
            secrets: secrets,
            cookies: cookies,
            http: http
        )
        let controller = SessionController(
            store: opened.store,
            secrets: secrets,
            session: session
        )
        _model = StateObject(wrappedValue: AppViewModel(
            store: opened.store,
            storageError: opened.storageError,
            secrets: secrets,
            cookies: cookies,
            http: http,
            trustStore: trustStore,
            session: session,
            controller: controller,
            supervisorClient: supervisorClient
        ))
    }

    var body: some Scene {
        WindowGroup {
            RootView(model: model)
                .task { await model.reload() }
                .onOpenURL { model.receiveConnection($0.absoluteString) }
        }
    }
}
