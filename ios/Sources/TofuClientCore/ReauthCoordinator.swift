import Foundation

/// Headless re-auth and interactive-SSO coordination — the testable core of
/// Android's `ReauthWebViewClient`, with every WebKit hook replaced by a closure.
///
/// Explicit state machine (`AuthMode`):
///   * `.headless`: code-server password or `.none` mode;
///   * `.interactivePending`: browser-owned SSO sign-in in progress, awaiting
///     protected-endpoint verification before re-arming 401/bridge triggers;
///   * `.interactiveVerified`: SSO session verified against Tofu/supervisor;
///     future 401s and `TofuNative.requestReauth` re-trigger recovery and
///     user-tapped external links open in Safari.
public final class ReauthCoordinator {

    public enum AuthMode: Equatable, Sendable {
        case headless
        case interactivePending
        case interactiveVerified
    }

    public enum Action: Equatable, Sendable {
        /// A headless login started; on success the WebView should reload.
        case reauthStarted
        /// MAX_CONSECUTIVE_FAILURES headless re-logins failed in a row (or a
        /// definitive bad-credentials verdict arrived) — drop to the server list.
        case exhausted
    }

    public static let maxConsecutiveFailures = 3

    private static let internalBrowserSchemes: Set<String> = ["about", "blob", "data"]
    private static let allowedExternalSchemes: Set<String> = ["mailto", "tel", "sms", "facetime", "maps"]

    private let configuredAuthType: AuthType
    private let sink: (Action) -> Void
    public private(set) var authMode: AuthMode
    public private(set) var inFlight = false
    public private(set) var consecutiveFailures = 0
    private var passwordContinuationAttempted = false

    public var isInteractiveAuth: Bool { authMode != .headless }
    public var needsInteractiveVerification: Bool { authMode == .interactivePending }

    public init(authType: AuthType, sink: @escaping (Action) -> Void) {
        self.configuredAuthType = authType
        self.authMode = authType == .interactiveSso ? .interactivePending : .headless
        self.sink = sink
    }

    /// The decision behind a navigation. Mirrors `shouldOverrideUrlLoading`.
    public enum NavigationVerdict: Equatable, Sendable {
        case allow
        /// Swallow the navigation and run headless re-auth; it will reload.
        case interceptForReauth
        /// Never load this in the WebView (safe external scheme on user gesture,
        /// or a gesture-driven main-frame hop to a foreign host). Hand to iOS.
        case openExternally
        /// Cancel unsafe/non-gestured external scheme navigation silently.
        case cancel
    }

    /// Main-frame redirect-to-login, main-frame 401, or `TofuNative.requestReauth`.
    public func trigger() {
        guard !inFlight else { return }
        switch authMode {
        case .headless:
            guard configuredAuthType == .codeServerPassword else { return }
        case .interactivePending:
            return
        case .interactiveVerified:
            authMode = .interactivePending
            passwordContinuationAttempted = false
        }
        inFlight = true
        sink(.reauthStarted)
    }

    /// Decide what to do with a navigation.
    /// - Internal browser schemes (`about:`, `blob:`, `data:`) always load
    ///   inside WKWebView and are NEVER passed to `UIApplication.shared.open`.
    /// - External non-HTTP schemes require main-frame user gesture and a safe
    ///   scheme allow-list.
    /// - Ungestured main-frame external redirects and `.none` login redirects
    ///   enter `.interactivePending` so SSO completion verification runs.
    public func navigationVerdict(
        url: String,
        isMainFrame: Bool,
        hasGesture: Bool,
        ownURL: String
    ) -> NavigationVerdict {
        guard let comps = URLComponents(string: url),
              let scheme = comps.scheme?.lowercased()
        else { return .allow }

        if Self.internalBrowserSchemes.contains(scheme) {
            return .allow
        }
        if scheme != "http" && scheme != "https" {
            if isMainFrame && hasGesture && Self.allowedExternalSchemes.contains(scheme) {
                return .openExternally
            }
            return .cancel
        }

        let targetURL = URL(string: url)
        let isSameOrigin = TrustedWebBridge.allowsURL(targetURL, serverURL: ownURL, isMainFrame: true)

        if isMainFrame && !hasGesture && !isSameOrigin {
            // An ungestured gateway redirect to an IdP enters interactive auth.
            handoffToBrowser()
            return .allow
        }

        if isMainFrame, let server = ServerUrl.parse(ownURL), server.isLoginURL(url) {
            if configuredAuthType == .none {
                handoffToBrowser()
                return .allow
            }
            switch authMode {
            case .interactivePending:
                return .allow
            case .interactiveVerified:
                authMode = .interactivePending
                passwordContinuationAttempted = false
                return .allow
            case .headless:
                trigger()
                return .interceptForReauth
            }
        }

        if isMainFrame && hasGesture && authMode != .interactivePending && !isSameOrigin {
            return .openExternally
        }
        return .allow
    }

    /// Enter browser-owned interactive SSO mode without rewriting saved policy.
    public func handoffToBrowser() {
        authMode = .interactivePending
        passwordContinuationAttempted = false
        inFlight = false
        consecutiveFailures = 0
    }

    /// Return to headless mode once `resumePasswordSignIn` succeeds.
    public func endInteractiveAuth() {
        authMode = .headless
        passwordContinuationAttempted = false
        inFlight = false
        consecutiveFailures = 0
    }

    /// Mark the current interactive SSO session verified against the server.
    public func noteVerifiedInteractiveSession() {
        if authMode == .interactivePending {
            authMode = .interactiveVerified
        }
    }

    /// Claim the one-shot password continuation attempt when an SSO flow lands
    /// back on the configured code-server `/login` page.
    public func claimPasswordContinuation(url: String, ownURL: String) -> Bool {
        guard authMode == .interactivePending,
              !passwordContinuationAttempted,
              let server = ServerUrl.parse(ownURL),
              server.isLoginURL(url) else { return false }
        passwordContinuationAttempted = true
        return true
    }

    /// The login attempt resolved (success OR failure). Only now is the
    /// trigger re-armed — and the failure cap (or immediate fatal exhaustion) enforced.
    public func settle(succeeded: Bool, fatal: Bool = false) {
        inFlight = false
        if succeeded {
            consecutiveFailures = 0
            return
        }
        if fatal {
            consecutiveFailures = 0
            sink(.exhausted)
            return
        }
        consecutiveFailures += 1
        if consecutiveFailures >= Self.maxConsecutiveFailures {
            consecutiveFailures = 0
            sink(.exhausted)
        }
    }

    /// `…/login`, `…/login?…`, `…/login#…` — code-server's gate bounce.
    public static func looksLikeLogin(_ url: String) -> Bool {
        ServerUrl.parseNavigation(url)?.path.split(separator: "/").last == "login"
    }
}
