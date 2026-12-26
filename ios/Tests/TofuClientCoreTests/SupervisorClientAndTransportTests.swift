import XCTest
@testable import TofuClientCore

final class SupervisorClientAndTransportTests: XCTestCase {

    func test_supervisor_client_reads_message_error_key_and_alreadyRunning() async {
        let http = FakeHTTPClient()
        let client = SupervisorClient(http: http, cookieProvider: { _ in "code-server-session=abc" })
        let profile = Profile(
            id: 1, alias: "srv", baseUrl: "https://h.example/proxy/15000/",
            authType: .codeServerPassword, projectPath: "/srv/tofu"
        )

        // tofu-manager 409 uses `"message"`, not `"error"`.
        await http.enqueue(makeResponse(409, body: #"{"ok":false,"message":"storage lease held by another process"}"#))
        let conflict = await client.start(profile)
        XCTAssertEqual(conflict, .failed(code: 409, message: "storage lease held by another process"))

        // POST /start with alreadyRunning: true reports running immediately.
        await http.enqueue(makeResponse(200, body: #"{"ok":true,"alreadyRunning":true,"message":"already running"}"#))
        let alreadyUp = await client.start(profile)
        XCTAssertEqual(alreadyUp, .ok(running: true))

        // POST /start while startup is still in progress reports running: false so caller polls.
        await http.enqueue(makeResponse(200, body: #"{"ok":true,"alreadyRunning":true,"message":"startup already in progress"}"#))
        let booting = await client.start(profile)
        XCTAssertEqual(booting, .ok(running: false))
    }

    func test_session_trust_store_normalizes_host_and_fingerprint() {
        let trust = SessionTrustStore()
        XCTAssertFalse(trust.isApproved(host: "[::1]", port: 8443, fingerprintSha256: "ABCD"))
        trust.approve(host: "::1", port: 8443, fingerprintSha256: "ABCD")
        XCTAssertTrue(trust.isApproved(host: "[::1]", port: 8443, fingerprintSha256: "abcd"))
        XCTAssertFalse(trust.isApproved(host: "[::1]", port: 443, fingerprintSha256: "abcd"))
        trust.clear()
        XCTAssertFalse(trust.isApproved(host: "::1", port: 8443, fingerprintSha256: "abcd"))
    }

    func test_login_form_decodes_uppercase_html_entities() throws {
        let server = try XCTUnwrap(ServerUrl.parse("https://h.example/proxy/15000/"))
        let page = try XCTUnwrap(URL(string: server.loginUrl))
        let html = gatewayForm(extra: #"<input type="hidden" name="csrf" value="a&AMP;b&#X2F;c">"#)
        let form = try XCTUnwrap(LoginForm.discover(html, pageUrl: page, server: server))
        XCTAssertEqual(form.fields["csrf"], "a&b/c")
    }

    func test_server_url_deep_percent_chain_rejects_secrets_linearly() {
        let prefix = "%" + String(repeating: "25", count: 200)
        XCTAssertNil(ServerUrl.parse("https://h.example/?\(prefix)74oken=secret"))
        XCTAssertNotNil(ServerUrl.parse("https://h.example/?workspace=50\(prefix)&label=ok"))
    }
}
