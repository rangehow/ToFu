import XCTest
@testable import TofuClientCore

final class CookieHeadersTests: XCTestCase {

    func test_parse_full_attributes() {
        let c = TofuCookie.parse(
            "code-server-session=abc; Domain=h.example; Path=/; Secure; HttpOnly; Max-Age=3600",
            nowMs: 1_000
        )!
        XCTAssertEqual(c.name, "code-server-session")
        XCTAssertEqual(c.value, "abc")
        XCTAssertEqual(c.path, "/")
        XCTAssertTrue(c.secure)
        XCTAssertTrue(c.httpOnly)
        XCTAssertEqual(c.expiresAtMs, 1_000 + 3_600_000)
        XCTAssertTrue(c.persistent)
    }

    func test_parse_session_cookie_has_no_expiry() {
        let c = TofuCookie.parse("code-server-session=abc; Path=/; HttpOnly")!
        XCTAssertNil(c.expiresAtMs)
        XCTAssertFalse(c.persistent)
    }

    func test_parse_rejects_junk() {
        XCTAssertNil(TofuCookie.parse("no-equals"))
        XCTAssertNil(TofuCookie.parse("=value"))
    }

    /// The cold-start-survival upgrade: a session cookie (no expiry) gets a
    /// Max-Age so the WebView keeps it across a cold start.
    func test_persistent_header_upgrades_session_cookie() {
        let c = TofuCookie(name: "code-server-session", value: "abc", path: "/",
                           expiresAtMs: nil, secure: true, httpOnly: true)
        XCTAssertEqual(
            CookieHeaders.toPersistentHeader(c),
            "code-server-session=abc; Path=/; Max-Age=\(CookieHeaders.persistSeconds); Secure; HttpOnly"
        )
    }

    func test_persistent_header_keeps_existing_lifetime() {
        let now: Int64 = 100_000
        let c = TofuCookie(name: "n", value: "v", path: "/app",
                           expiresAtMs: now + 5_000_000, secure: false, httpOnly: false)
        XCTAssertEqual(
            CookieHeaders.toPersistentHeader(c, nowMs: now),
            "n=v; Path=/app; Max-Age=5000"
        )
    }

    func test_dash_dated_1970_logout_cookie_parses_expired_and_is_not_persisted() throws {
        let cookie = try XCTUnwrap(TofuCookie.parse(
            "code-server-session=; Expires=Thu, 01-Jan-1970 00:00:00 GMT; Path=/; HttpOnly",
            nowMs: 1_700_000_000_000
        ))
        XCTAssertEqual(cookie.expiresAtMs, 0)
        let header = CookieHeaders.toPersistentHeader(cookie, nowMs: 1_700_000_000_000)
        XCTAssertTrue(header.contains("Max-Age=0"), header)
        XCTAssertFalse(header.contains("Max-Age=\(CookieHeaders.persistSeconds)"), header)
    }

    func test_individual_headers_do_not_split_commas_inside_cookie_values() {
        let combined = [
            "prefs=a=1,b=2; Path=/; Secure, idp=tok; Expires=Wed, 28 Oct 2037 00:00:00 GMT; Path=/; HttpOnly"
        ]
        let split = CookieHeaders.individualHeaders(combined)
        XCTAssertEqual(split.count, 2)
        XCTAssertEqual(split[0], "prefs=a=1,b=2; Path=/; Secure")
        XCTAssertEqual(split[1], "idp=tok; Expires=Wed, 28 Oct 2037 00:00:00 GMT; Path=/; HttpOnly")
    }
}
