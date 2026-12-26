import Foundation
#if canImport(Security) && canImport(CryptoKit)
import Security
import CryptoKit
#endif

/// Session-scoped ephemeral TLS trust overrides approved explicitly by the user
/// after `SecTrustEvaluateWithError` rejects a certificate (e.g., self-signed
/// LAN servers). Shared between `WKWebView` and `URLSessionHTTPClient` so an
/// approved server works across web loads, native probes, login, and supervisor
/// calls without persisting unverified exceptions across launches.
public final class SessionTrustStore: @unchecked Sendable {
    private struct Entry: Hashable {
        let host: String
        let port: Int
        let fingerprintSha256: String
    }

    private let lock = NSLock()
    private var approved: Set<Entry> = []

    public init() {}

    public func approve(host: String, port: Int, fingerprintSha256: String) {
        let key = Entry(
            host: Self.normalizeHost(host),
            port: port,
            fingerprintSha256: fingerprintSha256.lowercased()
        )
        lock.lock()
        approved.insert(key)
        lock.unlock()
    }

    public func isApproved(host: String, port: Int, fingerprintSha256: String) -> Bool {
        let key = Entry(
            host: Self.normalizeHost(host),
            port: port,
            fingerprintSha256: fingerprintSha256.lowercased()
        )
        lock.lock()
        let result = approved.contains(key)
        lock.unlock()
        return result
    }

    public func clear() {
        lock.lock()
        approved.removeAll()
        lock.unlock()
    }

    private static func normalizeHost(_ host: String) -> String {
        host.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
    }

    #if canImport(Security) && canImport(CryptoKit)
    /// Evaluates system trust before deciding whether to prompt the user.
    /// Returns `true` for valid CA-signed certificates.
    public static func evaluateServerTrust(_ trust: SecTrust) -> Bool {
        var cfError: CFError?
        return SecTrustEvaluateWithError(trust, &cfError)
    }

    /// Lowercase hex SHA-256 fingerprint of the leaf certificate presented by
    /// the peer, or `nil` if the trust object has no leaf certificate.
    public static func leafFingerprintSha256(for trust: SecTrust) -> String? {
        guard let chain = SecTrustCopyCertificateChain(trust) as? [SecCertificate],
              let leaf = chain.first else { return nil }
        let der = SecCertificateCopyData(leaf) as Data
        let digest = SHA256.hash(data: der)
        return digest.map { String(format: "%02x", $0) }.joined()
    }
    #endif
}
