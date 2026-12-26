import SwiftUI
import UIKit
import WebKit
import TofuClientCore

/// The hosted Tofu SPA. Port of WebScreen.kt + ReauthWebViewClient.kt — every
/// WebKit policy decision is delegated to ``ReauthCoordinator``,
/// ``TrustedWebBridge``, ``SessionTrustStore``, and ``SessionManager``.
///
/// Key invariants:
///  * valid CA-signed TLS certificates pass via `SecTrustEvaluateWithError`
///    without prompting; untrusted certs queue in FIFO order (never dropping
///    a WebKit completion handler) and share ephemeral approval with
///    `URLSessionHTTPClient` via `SessionTrustStore`;
///  * JS bridge injection and message/media handlers are scoped to the
///    configured origin AND base-path prefix; camera always prompts;
///  * downloads (`WKDownloadDelegate`), JS `alert`/`confirm`/`prompt`, in-app
///    SSO popups (`createWebViewWith`), HTTP >= 500, and committed `didFail`
///    are all handled natively;
///  * layout respects safe-area insets with collapsed top-bar tools so chrome
///    never overlaps the SPA header or bottom Send button.
struct WebScreenView: View {
    let profile: Profile
    let onBack: () -> Void

    @StateObject private var store: WebViewStore
    @Environment(\.scenePhase) private var scenePhase

    init(
        profile: Profile,
        session: SessionManager,
        trustStore: SessionTrustStore,
        onBack: @escaping () -> Void
    ) {
        self.profile = profile
        self.onBack = onBack
        _store = StateObject(wrappedValue: WebViewStore(
            profile: profile,
            session: session,
            trustStore: trustStore,
            onBack: onBack
        ))
    }

    var body: some View {
        ZStack {
            WebViewRepresentable(store: store)

            if !store.firstLoadDone || store.progress < 1 {
                ProgressView(value: store.progress)
                    .progressViewStyle(.linear)
                    .frame(maxHeight: .infinity, alignment: .top)
            }

            if let loadError = store.loadError {
                errorCover(loadError)
            } else if !store.firstLoadDone {
                loadingCover
            }

            chrome

            if store.diagCopied {
                Text("Diagnostics copied — paste to the maintainer")
                    .font(.callout)
                    .padding(.horizontal, 14).padding(.vertical, 10)
                    .background(.ultraThinMaterial)
                    .clipShape(Capsule())
                    .frame(maxHeight: .infinity, alignment: .bottom)
                    .padding(.bottom, 24)
                    .transition(.opacity)
            }
        }
        .alert("Unverified certificate", isPresented: $store.tlsPrompt) {
            Button("Proceed once", role: .destructive) { store.answerTls(proceed: true) }
            Button("Cancel", role: .cancel) { store.answerTls(proceed: false) }
        } message: {
            Text(store.tlsPromptMessage)
        }
        .alert("Session expired", isPresented: $store.exhaustedAlert) {
            Button("Back to servers", action: onBack)
        } message: {
            Text("The saved sign-in no longer works (password changed or gateway down). Fix it from the server list.")
        }
        .alert(store.jsAlertMessage, isPresented: $store.jsAlertPresented) {
            Button("OK") { store.answerJsAlert() }
        }
        .alert(store.jsConfirmMessage, isPresented: $store.jsConfirmPresented) {
            Button("OK") { store.answerJsConfirm(true) }
            Button("Cancel", role: .cancel) { store.answerJsConfirm(false) }
        }
        .sheet(isPresented: $store.jsPromptPresented, onDismiss: {
            store.cancelPendingJsPromptIfNeeded()
        }) {
            JsPromptSheet(
                prompt: store.jsPromptMessage,
                text: $store.jsPromptInput,
                onSubmit: { store.answerJsPrompt($0) },
                onCancel: { store.answerJsPrompt(nil) }
            )
        }
        .sheet(item: $store.popupSession, onDismiss: {
            store.closePopup()
        }) { popup in
            PopupWebViewSheet(webView: popup.webView, onClose: { store.closePopup() })
        }
        .sheet(item: $store.exportedDownload, onDismiss: {
            store.clearExportedDownload()
        }) { item in
            ActivityShareSheet(url: item.url)
        }
        .onChange(of: scenePhase) { store.postVisibility(hidden: $0 != .active) }
    }

    private var chrome: some View {
        VStack {
            HStack {
                Button(action: store.goBackOrExit) {
                    Image(systemName: "chevron.left")
                        .font(.body.weight(.semibold))
                        .frame(width: 36, height: 36)
                        .background(.ultraThinMaterial)
                        .clipShape(Circle())
                }
                Spacer()
                Menu {
                    Button {
                        store.reload()
                    } label: {
                        Label("Reload", systemImage: "arrow.clockwise")
                    }
                    Button {
                        store.runDiagnostics()
                    } label: {
                        Label("Copy diagnostics", systemImage: "stethoscope")
                    }
                } label: {
                    Image(systemName: "ellipsis")
                        .font(.body.weight(.semibold))
                        .frame(width: 36, height: 36)
                        .background(.ultraThinMaterial)
                        .clipShape(Circle())
                }
            }
            .padding(.horizontal, 12)
            .padding(.top, 8)
            Spacer()
        }
    }

    private var loadingCover: some View {
        VStack(spacing: 12) {
            ProgressView()
            Text("Opening \(profile.alias)…")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(.systemBackground))
    }

    private func errorCover(_ message: String) -> some View {
        VStack(spacing: 12) {
            Image(systemName: "wifi.exclamationmark")
                .font(.largeTitle)
                .foregroundStyle(.secondary)
            Text("Couldn't reach \(profile.alias)")
                .font(.headline)
            Text(message)
                .font(.caption)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 32)
            HStack(spacing: 12) {
                Button("Back", action: onBack).buttonStyle(.bordered)
                Button("Copy diagnostics", action: store.runDiagnostics).buttonStyle(.bordered)
                Button("Retry", action: store.reload).buttonStyle(.borderedProminent)
            }
            .padding(.top, 8)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(.systemBackground))
    }
}

/// Active modal popup WebView (e.g. corporate SSO / OAuth popup sharing cookies).
struct PopupWebViewSession: Identifiable {
    let id = UUID()
    let webView: WKWebView
}

/// Downloaded file staged for the iOS share / save sheet.
struct ExportedDownload: Identifiable {
    let id = UUID()
    let url: URL
}

/// Owns the WKWebView and implements its delegates; every policy decision is
/// delegated to the core. @MainActor: all WK delegate callbacks are main-thread.
@MainActor
final class WebViewStore: NSObject, ObservableObject {

    private static let maxDiagPayloadBytes = 1_048_576

    private struct PendingTlsChallenge {
        let challenge: URLAuthenticationChallenge
        let handler: (URLSession.AuthChallengeDisposition, URLCredential?) -> Void
        let host: String
        let port: Int
        let fingerprintSha256: String?
    }

    @Published var progress: Double = 0
    @Published var firstLoadDone = false
    @Published var loadError: String?
    @Published var tlsPrompt = false
    @Published var tlsPromptMessage = "The server's certificate could not be verified. Proceeding trusts it for this session only."
    @Published var exhaustedAlert = false
    @Published var diagCopied = false
    @Published var jsAlertPresented = false
    @Published var jsAlertMessage = ""
    @Published var jsConfirmPresented = false
    @Published var jsConfirmMessage = ""
    @Published var jsPromptPresented = false
    @Published var jsPromptMessage = ""
    @Published var jsPromptInput = ""
    @Published var popupSession: PopupWebViewSession?
    @Published var exportedDownload: ExportedDownload?

    let profile: Profile
    private let session: SessionManager
    private let trustStore: SessionTrustStore
    private let onBack: () -> Void

    private(set) var webView: WKWebView?
    private weak var popupWebView: WKWebView?
    private var reauth: ReauthCoordinator!
    private var progressObservation: NSKeyValueObservation?
    private var tlsQueue: [PendingTlsChallenge] = []
    private var jsAlertHandler: (() -> Void)?
    private var jsConfirmHandler: ((Bool) -> Void)?
    private var jsPromptHandler: ((String?) -> Void)?
    private var activeDownloads: [ObjectIdentifier: WKDownload] = [:]
    private var downloadDestinations: [ObjectIdentifier: URL] = [:]
    private var reauthTask: Task<Void, Never>?
    private var completionTask: Task<Void, Never>?
    private var diagToastTask: Task<Void, Never>?
    private var browserProfile: Profile
    private var isHidden = false
    private var disposed = false

    init(
        profile: Profile,
        session: SessionManager,
        trustStore: SessionTrustStore,
        onBack: @escaping () -> Void
    ) {
        self.profile = profile
        self.browserProfile = profile
        self.session = session
        self.trustStore = trustStore
        self.onBack = onBack
        super.init()
        self.reauth = ReauthCoordinator(authType: profile.authType) { [weak self] action in
            guard let self else { return }
            if Thread.isMainThread {
                MainActor.assumeIsolated { self.handleReauth(action) }
            } else {
                Task { @MainActor [weak self] in self?.handleReauth(action) }
            }
        }
    }

    // MARK: - WebView construction

    func makeWebView() -> WKWebView {
        let config = WKWebViewConfiguration()
        // The SAME default data store WebKitCookieSink writes to — headless
        // login's injected session cookie must be visible here.
        config.websiteDataStore = .default()
        config.allowsInlineMediaPlayback = true
        config.mediaTypesRequiringUserActionForPlayback = []
        config.preferences.javaScriptCanOpenWindowsAutomatically = true

        let userContent = WKUserContentController()
        // Bridge shims at document start, gated at runtime to the configured
        // origin AND base-path prefix so neither third-party SSO IdPs nor
        // sibling proxy apps receive window.TofuNative / window.TofuDiag.
        if let server = ServerUrl.parse(profile.baseUrl),
           let basePath = TrustedWebBridge.normalizedBasePath(for: profile.baseUrl) {
            let originLiteral = Self.jsStringLiteral(server.origin)
            let basePathLiteral = Self.jsStringLiteral(basePath)
            let startJs = """
            (function(){
              var allowedOrigin=\(originLiteral);
              var basePath=\(basePathLiteral);
              var path=(window.location.pathname||'').replace(/\\/+$/,'');
              if(window.location.origin!==allowedOrigin)return;
              if(basePath&&path!==basePath&&path.indexOf(basePath+'/')!==0)return;
              window.TofuNative={requestReauth:function(r){try{window.webkit.messageHandlers.tofuNative.postMessage({reason:String(r)})}catch(e){}}};
              window.TofuDiag={deliver:function(s){try{window.webkit.messageHandlers.tofuDiag.postMessage(String(s))}catch(e){}}};
            })();
            """
            userContent.addUserScript(WKUserScript(
                source: startJs, injectionTime: .atDocumentStart, forMainFrameOnly: true
            ))
        }
        let weakHandler = WeakScriptMessageHandler(delegate: self)
        userContent.add(weakHandler, name: "tofuNative")
        userContent.add(weakHandler, name: "tofuDiag")
        config.userContentController = userContent

        let webView = WKWebView(frame: .zero, configuration: config)
        webView.navigationDelegate = self
        webView.uiDelegate = self
        #if DEBUG
        if #available(iOS 16.4, *) { webView.isInspectable = true }
        #endif
        webView.allowsBackForwardNavigationGestures = true

        progressObservation = webView.observe(\.estimatedProgress) { [weak self] wv, _ in
            Task { @MainActor in self?.progress = wv.estimatedProgress }
        }
        self.webView = webView
        loadBaseUrl(into: webView)
        return webView
    }

    private func loadBaseUrl(into webView: WKWebView) {
        guard let url = ServerUrl.parse(profile.baseUrl)?.components.url else {
            firstLoadDone = true
            loadError = "Invalid server URL"
            return
        }
        webView.load(URLRequest(url: url))
    }

    func dispose() {
        disposed = true
        reauthTask?.cancel(); completionTask?.cancel(); diagToastTask?.cancel()
        reauthTask = nil; completionTask = nil; diagToastTask = nil

        // Never drop any WebKit completion handler on teardown.
        let pendingTls = tlsQueue
        tlsQueue.removeAll()
        tlsPrompt = false
        for item in pendingTls {
            item.handler(.cancelAuthenticationChallenge, nil)
        }
        if let alert = jsAlertHandler { jsAlertHandler = nil; alert() }
        if let confirm = jsConfirmHandler { jsConfirmHandler = nil; confirm(false) }
        if let prompt = jsPromptHandler { jsPromptHandler = nil; prompt(nil) }
        jsAlertPresented = false; jsConfirmPresented = false; jsPromptPresented = false

        for (_, download) in activeDownloads {
            download.cancel(nil)
        }
        activeDownloads.removeAll()
        for (_, url) in downloadDestinations {
            try? FileManager.default.removeItem(at: url)
        }
        downloadDestinations.removeAll()
        clearExportedDownload()
        closePopup()

        progressObservation?.invalidate(); progressObservation = nil
        webView?.stopLoading()
        webView?.navigationDelegate = nil; webView?.uiDelegate = nil
        webView?.configuration.userContentController.removeScriptMessageHandler(forName: "tofuNative")
        webView?.configuration.userContentController.removeScriptMessageHandler(forName: "tofuDiag")
        webView = nil
    }

    // MARK: - Chrome actions

    func goBackOrExit() {
        if popupSession != nil {
            closePopup()
            return
        }
        if loadError != nil {
            onBack()
            return
        }
        if let wv = webView, wv.canGoBack {
            wv.goBack()
        } else {
            onBack()
        }
    }

    func reload() {
        loadError = nil
        guard let wv = webView else { return }
        if let current = wv.url, current.absoluteString != "about:blank" {
            wv.reload()
        } else {
            loadBaseUrl(into: wv)
        }
    }

    func postVisibility(hidden: Bool) {
        isHidden = hidden
        guard let wv = webView else { return }
        let js = "(function(){try{document.dispatchEvent(new CustomEvent("
            + "'tofu:native-visibility',{detail:{hidden:\(hidden)}}));}catch(e){}})()"
        wv.evaluateJavaScript(js, completionHandler: nil)
    }

    func runDiagnostics() {
        guard let wv = webView else {
            copyDiagnostics("{\"error\":\"webView not ready\"}")
            return
        }
        let js = """
        (function(){
          try {
            if (!window.TofuDiag || typeof window.TofuDiag.deliver !== 'function') { return; }
            if (typeof window.__tofuCollectDiagnostics !== 'function') {
              window.TofuDiag.deliver('{"error":"diagnostics collector missing — web build predates diag_collect.js; Refresh once on a newer server build"}');
              return;
            }
            Promise.resolve(window.__tofuCollectDiagnostics()).then(
              function(s){ window.TofuDiag.deliver(String(s)); },
              function(e){ window.TofuDiag.deliver('{"error":"collector rejected: '+(e&&e.message||e)+'"}'); }
            );
          } catch (e) {
            if (window.TofuDiag && typeof window.TofuDiag.deliver === 'function') {
              window.TofuDiag.deliver('{"error":"collector threw: '+(e&&e.message||e)+'"}');
            }
          }
        })();
        """
        wv.evaluateJavaScript(js, completionHandler: nil)
    }

    private func copyDiagnostics(_ json: String) {
        guard json.utf8.count <= Self.maxDiagPayloadBytes else { return }
        UIPasteboard.general.string = json
        withAnimation { diagCopied = true }
        diagToastTask?.cancel()
        diagToastTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 2_500_000_000)
            guard !Task.isCancelled, let self, !self.disposed else { return }
            withAnimation { self.diagCopied = false }
        }
    }

    // MARK: - TLS FIFO queue

    private func enqueueTlsChallenge(_ item: PendingTlsChallenge) {
        tlsQueue.append(item)
        presentNextTlsIfNeeded()
    }

    private func presentNextTlsIfNeeded() {
        guard !tlsPrompt, let head = tlsQueue.first else { return }
        if let fp = head.fingerprintSha256 {
            tlsPromptMessage = "The certificate for \(head.host):\(head.port) could not be verified (SHA-256 \(fp.prefix(16))…). Proceeding trusts it for this session only."
        } else {
            tlsPromptMessage = "The certificate for \(head.host):\(head.port) could not be verified. Proceeding trusts it for this session only."
        }
        tlsPrompt = true
    }

    func answerTls(proceed: Bool) {
        guard !tlsQueue.isEmpty else {
            tlsPrompt = false
            return
        }
        let head = tlsQueue.removeFirst()
        tlsPrompt = false
        if proceed, let trust = head.challenge.protectionSpace.serverTrust {
            if let fp = head.fingerprintSha256 {
                trustStore.approve(host: head.host, port: head.port, fingerprintSha256: fp)
            }
            head.handler(.useCredential, URLCredential(trust: trust))
            // Auto-satisfy any queued challenges matching the same approved cert.
            var remaining: [PendingTlsChallenge] = []
            for queued in tlsQueue {
                if let qfp = queued.fingerprintSha256,
                   let qTrust = queued.challenge.protectionSpace.serverTrust,
                   trustStore.isApproved(host: queued.host, port: queued.port, fingerprintSha256: qfp) {
                    queued.handler(.useCredential, URLCredential(trust: qTrust))
                } else {
                    remaining.append(queued)
                }
            }
            tlsQueue = remaining
        } else {
            head.handler(.cancelAuthenticationChallenge, nil)
        }
        presentNextTlsIfNeeded()
    }

    // MARK: - JS dialog & popup & download completion

    func answerJsAlert() {
        let handler = jsAlertHandler
        jsAlertHandler = nil
        jsAlertPresented = false
        handler?()
    }

    func answerJsConfirm(_ confirmed: Bool) {
        let handler = jsConfirmHandler
        jsConfirmHandler = nil
        jsConfirmPresented = false
        handler?(confirmed)
    }

    func answerJsPrompt(_ text: String?) {
        let handler = jsPromptHandler
        jsPromptHandler = nil
        jsPromptPresented = false
        handler?(text)
    }

    func cancelPendingJsPromptIfNeeded() {
        if jsPromptHandler != nil {
            answerJsPrompt(nil)
        }
    }

    func closePopup() {
        popupWebView?.stopLoading()
        popupWebView?.navigationDelegate = nil
        popupWebView?.uiDelegate = nil
        popupWebView = nil
        popupSession = nil
    }

    func clearExportedDownload() {
        if let item = exportedDownload {
            try? FileManager.default.removeItem(at: item.url)
        }
        exportedDownload = nil
    }

    // MARK: - Re-auth

    private func handleReauth(_ action: ReauthCoordinator.Action) {
        guard !disposed else { return }
        switch action {
        case .reauthStarted:
            reauthTask?.cancel()
            reauthTask = Task { [weak self] in
                guard let self, !self.disposed else { return }
                let result = await self.session.login(self.profile)
                guard !Task.isCancelled, !self.disposed else { return }
                switch result {
                case .success:
                    self.reauth.settle(succeeded: true)
                    if let wv = self.webView {
                        if let current = wv.url, current.absoluteString != "about:blank" {
                            wv.reload()
                        } else {
                            self.loadBaseUrl(into: wv)
                        }
                    }
                case .incompatible(let message):
                    self.firstLoadDone = true
                    self.loadError = message
                    self.reauth.settle(succeeded: false, fatal: true)
                case .badCredentials:
                    self.reauth.settle(succeeded: false, fatal: true)
                case .needsInteractiveSso:
                    self.browserProfile = InteractiveSso.profileForWebView(self.profile, result: result)
                    self.reauth.handoffToBrowser()
                    if let wv = self.webView {
                        self.loadBaseUrl(into: wv)
                    }
                case .error:
                    self.reauth.settle(succeeded: false)
                }
            }
        case .exhausted:
            exhaustedAlert = true
        }
    }

    private static func jsStringLiteral(_ value: String) -> String {
        guard let data = try? JSONSerialization.data(withJSONObject: [value]),
              let encoded = String(data: data, encoding: .utf8),
              encoded.count >= 2 else {
            return "\"\""
        }
        return String(encoded.dropFirst().dropLast())
    }
}

// MARK: - WKNavigationDelegate

extension WebViewStore: WKNavigationDelegate {

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationAction: WKNavigationAction,
        decisionHandler: @escaping (WKNavigationActionPolicy) -> Void
    ) {
        if navigationAction.shouldPerformDownload {
            decisionHandler(.download)
            return
        }
        guard let url = navigationAction.request.url else {
            decisionHandler(.allow)
            return
        }
        // Popup WebView (e.g. OAuth modal) only permits standard web schemes.
        if webView !== self.webView {
            let scheme = url.scheme?.lowercased() ?? ""
            if ["http", "https", "about", "blob", "data"].contains(scheme) {
                decisionHandler(.allow)
            } else {
                decisionHandler(.cancel)
            }
            return
        }
        // targetFrame == nil is handled via WKUIDelegate.createWebViewWith when
        // possible; if reached here without createWebViewWith, open external
        // http(s) links only when user-initiated outside interactive SSO.
        if navigationAction.targetFrame == nil {
            let scheme = url.scheme?.lowercased() ?? ""
            if (scheme == "http" || scheme == "https"),
               navigationAction.navigationType == .linkActivated,
               !reauth.isInteractiveAuth {
                UIApplication.shared.open(url)
                decisionHandler(.cancel)
                return
            }
            decisionHandler(.allow)
            return
        }
        let verdict = reauth.navigationVerdict(
            url: url.absoluteString,
            isMainFrame: navigationAction.targetFrame?.isMainFrame ?? false,
            hasGesture: navigationAction.navigationType == .linkActivated,
            ownURL: profile.baseUrl
        )
        switch verdict {
        case .allow:
            decisionHandler(.allow)
        case .interceptForReauth:
            decisionHandler(.cancel)
        case .openExternally:
            UIApplication.shared.open(url)
            decisionHandler(.cancel)
        case .cancel:
            decisionHandler(.cancel)
        }
    }

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationResponse: WKNavigationResponse,
        decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void
    ) {
        let http = navigationResponse.response as? HTTPURLResponse
        let isAttachment = http?.value(forHTTPHeaderField: "Content-Disposition")?
            .lowercased().contains("attachment") == true

        if webView === self.webView,
           navigationResponse.isForMainFrame,
           let http {
            if http.statusCode == 401,
               TrustedWebBridge.allowsURL(http.url, serverURL: profile.baseUrl, isMainFrame: true) {
                reauth.trigger()
            } else if http.statusCode >= 500 {
                firstLoadDone = true
                loadError = LoginRetryPolicy.isWarmingStatus(http.statusCode)
                    ? LoginRetryPolicy.warmingMessage("the proxy answered HTTP \(http.statusCode)")
                    : "The server returned HTTP \(http.statusCode)."
                decisionHandler(.cancel)
                return
            }
        }

        if !navigationResponse.canShowMIMEType || isAttachment {
            decisionHandler(.download)
            return
        }
        decisionHandler(.allow)
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        registerDownload(download)
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        registerDownload(download)
    }

    private func registerDownload(_ download: WKDownload) {
        download.delegate = self
        activeDownloads[ObjectIdentifier(download)] = download
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        guard webView === self.webView else { return }
        firstLoadDone = true
        loadError = nil
        postVisibility(hidden: isHidden)

        guard !disposed,
              reauth.needsInteractiveVerification,
              let finished = webView.url?.absoluteString else { return }
        completionTask?.cancel()
        let shouldResumePassword = reauth.claimPasswordContinuation(url: finished, ownURL: profile.baseUrl)
        var interactiveProfile = browserProfile
        interactiveProfile.authType = .interactiveSso
        completionTask = Task { [weak self] in
            guard let self else { return }
            if shouldResumePassword {
                let result = await self.session.resumePasswordSignIn(self.profile, finishedUrl: finished)
                guard !Task.isCancelled, !self.disposed else { return }
                if case .success? = result {
                    self.reauth.endInteractiveAuth()
                    if let wv = self.webView { self.loadBaseUrl(into: wv) }
                    return
                }
                if case .incompatible(let message)? = result {
                    self.loadError = message
                    return
                }
            }
            let verified = await self.session.noteInteractiveSignIn(interactiveProfile, finishedUrl: finished)
            guard !Task.isCancelled, !self.disposed else { return }
            if verified {
                self.reauth.noteVerifiedInteractiveSession()
            }
        }
    }

    func webView(
        _ webView: WKWebView,
        didFailProvisionalNavigation navigation: WKNavigation!,
        withError error: Error
    ) {
        guard webView === self.webView else { return }
        handleNavigationFailure(error)
    }

    func webView(
        _ webView: WKWebView,
        didFail navigation: WKNavigation!,
        withError error: Error
    ) {
        guard webView === self.webView else { return }
        handleNavigationFailure(error)
    }

    private func handleNavigationFailure(_ error: Error) {
        let nsError = error as NSError
        guard nsError.domain == NSURLErrorDomain, nsError.code != NSURLErrorCancelled else { return }
        firstLoadDone = true
        loadError = nsError.localizedDescription
    }

    func webView(
        _ webView: WKWebView,
        didReceive challenge: URLAuthenticationChallenge,
        completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void
    ) {
        guard !disposed else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        guard challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              let trust = challenge.protectionSpace.serverTrust else {
            completionHandler(.performDefaultHandling, nil)
            return
        }
        // Valid CA-signed certificates pass immediately without prompting.
        if SessionTrustStore.evaluateServerTrust(trust) {
            completionHandler(.performDefaultHandling, nil)
            return
        }
        let host = challenge.protectionSpace.host
        let port = challenge.protectionSpace.port
        let fingerprint = SessionTrustStore.leafFingerprintSha256(for: trust)
        if let fingerprint, trustStore.isApproved(host: host, port: port, fingerprintSha256: fingerprint) {
            completionHandler(.useCredential, URLCredential(trust: trust))
            return
        }
        enqueueTlsChallenge(PendingTlsChallenge(
            challenge: challenge,
            handler: completionHandler,
            host: host,
            port: port,
            fingerprintSha256: fingerprint
        ))
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        guard webView === self.webView else {
            closePopup()
            return
        }
        onBack()
    }
}

// MARK: - WKDownloadDelegate

extension WebViewStore: WKDownloadDelegate {

    func download(
        _ download: WKDownload,
        decideDestinationUsing response: URLResponse,
        suggestedFilename: String,
        completionHandler: @escaping (URL?) -> Void
    ) {
        guard !disposed else {
            completionHandler(nil)
            return
        }
        let rawName = URL(fileURLWithPath: suggestedFilename).lastPathComponent
        let safeName = rawName.isEmpty || rawName == "." || rawName == ".." ? "download" : rawName
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tofu-downloads", isDirectory: true)
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            let dest = directory.appendingPathComponent("\(UUID().uuidString)-\(safeName)")
            downloadDestinations[ObjectIdentifier(download)] = dest
            completionHandler(dest)
        } catch {
            completionHandler(nil)
        }
    }

    func downloadDidFinish(_ download: WKDownload) {
        let key = ObjectIdentifier(download)
        activeDownloads.removeValue(forKey: key)
        guard let dest = downloadDestinations.removeValue(forKey: key) else { return }
        guard !disposed else {
            try? FileManager.default.removeItem(at: dest)
            return
        }
        clearExportedDownload()
        exportedDownload = ExportedDownload(url: dest)
    }

    func download(_ download: WKDownload, didFailWithError error: Error, resumeData: Data?) {
        let key = ObjectIdentifier(download)
        activeDownloads.removeValue(forKey: key)
        if let dest = downloadDestinations.removeValue(forKey: key) {
            try? FileManager.default.removeItem(at: dest)
        }
    }
}

// MARK: - WKUIDelegate

extension WebViewStore: WKUIDelegate {

    /// Open window.open / target=_blank popups in-app when sharing cookies
    /// during SSO/auth or same-origin flows; user-tapped foreign links outside
    /// interactive auth open in Safari.
    func webView(
        _ webView: WKWebView,
        createWebViewWith configuration: WKWebViewConfiguration,
        for navigationAction: WKNavigationAction,
        windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
        guard !disposed else { return nil }
        if let url = navigationAction.request.url {
            let scheme = url.scheme?.lowercased() ?? ""
            if scheme == "http" || scheme == "https" {
                let isSameOrigin = TrustedWebBridge.allowsURL(url, serverURL: profile.baseUrl, isMainFrame: true)
                if !reauth.isInteractiveAuth && !isSameOrigin && navigationAction.navigationType == .linkActivated {
                    UIApplication.shared.open(url)
                    return nil
                }
            }
        }
        closePopup()
        let popup = WKWebView(frame: .zero, configuration: configuration)
        popup.navigationDelegate = self
        popup.uiDelegate = self
        popupWebView = popup
        popupSession = PopupWebViewSession(webView: popup)
        return popup
    }

    func webViewDidClose(_ webView: WKWebView) {
        if webView === popupWebView {
            closePopup()
        }
    }

    func webView(
        _ webView: WKWebView,
        runJavaScriptAlertPanelWithMessage message: String,
        initiatedByFrame frame: WKFrameInfo,
        completionHandler: @escaping () -> Void
    ) {
        guard !disposed else { completionHandler(); return }
        if let prior = jsAlertHandler { jsAlertHandler = nil; prior() }
        jsAlertMessage = message
        jsAlertHandler = completionHandler
        jsAlertPresented = true
    }

    func webView(
        _ webView: WKWebView,
        runJavaScriptConfirmPanelWithMessage message: String,
        initiatedByFrame frame: WKFrameInfo,
        completionHandler: @escaping (Bool) -> Void
    ) {
        guard !disposed else { completionHandler(false); return }
        if let prior = jsConfirmHandler { jsConfirmHandler = nil; prior(false) }
        jsConfirmMessage = message
        jsConfirmHandler = completionHandler
        jsConfirmPresented = true
    }

    func webView(
        _ webView: WKWebView,
        runJavaScriptTextInputPanelWithPrompt prompt: String,
        defaultText: String?,
        initiatedByFrame frame: WKFrameInfo,
        completionHandler: @escaping (String?) -> Void
    ) {
        guard !disposed else { completionHandler(nil); return }
        if let prior = jsPromptHandler { jsPromptHandler = nil; prior(nil) }
        jsPromptMessage = prompt
        jsPromptInput = defaultText ?? ""
        jsPromptHandler = completionHandler
        jsPromptPresented = true
    }

    /// getUserMedia: auto-grant microphone ONLY on the exact trusted Tofu
    /// origin + base-path prefix; always prompt for camera so silent video
    /// capture is impossible.
    func webView(
        _ webView: WKWebView,
        requestMediaCapturePermissionFor origin: WKSecurityOrigin,
        initiatedByFrame frame: WKFrameInfo,
        type: WKMediaCaptureType,
        decisionHandler: @escaping (WKPermissionDecision) -> Void
    ) {
        let trusted = TrustedWebBridge.allowsPage(
            serverURL: profile.baseUrl,
            pageURL: webView.url,
            scheme: origin.protocol,
            host: origin.host,
            port: origin.port,
            isMainFrame: frame.isMainFrame
        )
        decisionHandler(trusted && type == .microphone ? .grant : .prompt)
    }
}

// MARK: - WKScriptMessageHandler

extension WebViewStore: WKScriptMessageHandler {

    func userContentController(
        _ userContentController: WKUserContentController,
        didReceive message: WKScriptMessage
    ) {
        let origin = message.frameInfo.securityOrigin
        guard !disposed,
              TrustedWebBridge.allowsPage(
                  serverURL: profile.baseUrl,
                  pageURL: webView?.url,
                  scheme: origin.protocol,
                  host: origin.host,
                  port: origin.port,
                  isMainFrame: message.frameInfo.isMainFrame
              ) else { return }
        switch message.name {
        case "tofuNative":
            reauth.trigger()
        case "tofuDiag":
            guard let json = message.body as? String else { return }
            copyDiagnostics(json)
        default:
            break
        }
    }
}

/// WKUserContentController RETAINS its message handlers; a proxy keeps the
/// store out of that cycle.
private final class WeakScriptMessageHandler: NSObject, WKScriptMessageHandler {
    weak var delegate: WKScriptMessageHandler?
    init(delegate: WKScriptMessageHandler) { self.delegate = delegate }
    func userContentController(
        _ userContentController: WKUserContentController,
        didReceive message: WKScriptMessage
    ) {
        delegate?.userContentController(userContentController, didReceive: message)
    }
}

private struct WebViewRepresentable: UIViewRepresentable {
    let store: WebViewStore

    func makeCoordinator() -> WebViewStore { store }

    static func dismantleUIView(_ uiView: WKWebView, coordinator: WebViewStore) { coordinator.dispose() }

    func makeUIView(context: Context) -> WKWebView {
        store.makeWebView()
    }

    func updateUIView(_ uiView: WKWebView, context: Context) {}
}

private struct ExistingWebViewRepresentable: UIViewRepresentable {
    let webView: WKWebView
    func makeUIView(context: Context) -> WKWebView { webView }
    func updateUIView(_ uiView: WKWebView, context: Context) {}
}

private struct PopupWebViewSheet: View {
    let webView: WKWebView
    let onClose: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text("Sign in").font(.headline)
                Spacer()
                Button("Done", action: onClose)
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
            Divider()
            ExistingWebViewRepresentable(webView: webView)
        }
    }
}

private struct JsPromptSheet: View {
    let prompt: String
    @Binding var text: String
    let onSubmit: (String) -> Void
    let onCancel: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text(prompt)
                .font(.headline)
            TextField("", text: $text)
                .textFieldStyle(.roundedBorder)
            HStack {
                Spacer()
                Button("Cancel", role: .cancel, action: onCancel)
                    .buttonStyle(.bordered)
                Button("OK") { onSubmit(text) }
                    .buttonStyle(.borderedProminent)
            }
            Spacer()
        }
        .padding(20)
    }
}

private struct ActivityShareSheet: UIViewControllerRepresentable {
    let url: URL
    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: [url], applicationActivities: nil)
    }
    func updateUIViewController(_ uiViewController: UIActivityViewController, context: Context) {}
}
