// Two test pages in the same ephemeral cookie store. Use the fixture CA
// only for these exact HTTPS origins. Never modify Keychain trust.
import WebKit

final class TestBrowser: NSObject, WKNavigationDelegate {
    let root: SecCertificate
    let origins: [URL]
    let store = WKWebsiteDataStore.nonPersistent()
    var pages: [WKWebView] = []
    var windows: [NSWindow] = []

    init(ca: SecCertificate, urls: [URL]) {
        root = ca
        origins = urls
    }

    func open(_ url: URL) {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = store
        // A background test window must still receive the live edit.
        config.preferences.inactiveSchedulingPolicy = .none
        let page = WKWebView(frame: NSRect(x: 0, y: 0, width: 430, height: 220), configuration: config)
        page.navigationDelegate = self
        let window = NSWindow(contentRect: page.frame, styleMask: .titled, backing: .buffered, defer: false)
        window.contentView = page
        window.title = "Cradle · Private HTTPS test"
        window.setFrameOrigin(NSPoint(x: 20 + 440 * pages.count, y: 60))
        window.orderFrontRegardless()
        windows.append(window)
        pages.append(page)
        page.load(URLRequest(url: url))
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        webView.evaluateJavaScript("window.isSecureContext") { secure, _ in
            guard secure as? Bool == true else { exit(3) }
        }
    }

    func webView(_ webView: WKWebView, didReceive challenge: URLAuthenticationChallenge,
                 completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        let space = challenge.protectionSpace
        guard space.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              origins.contains(where: { $0.host == space.host && $0.port == space.port }),
              let trust = space.serverTrust,
              SecTrustSetPolicies(trust, SecPolicyCreateSSL(true, space.host as CFString)) == errSecSuccess,
              SecTrustSetAnchorCertificates(trust, [root] as CFArray) == errSecSuccess,
              SecTrustSetAnchorCertificatesOnly(trust, true) == errSecSuccess,
              SecTrustSetNetworkFetchAllowed(trust, false) == errSecSuccess,
              SecTrustEvaluateWithError(trust, nil)
        else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        completionHandler(.useCredential, URLCredential(trust: trust))
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!,
                 withError error: Error) {
        fputs("WebKit navigation failed \((error as NSError).code)\n", stderr)
        exit(1)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let origins = CommandLine.arguments.dropFirst().compactMap { URL(string: $0) }
guard origins.count == 2, origins[0].host != origins[1].host,
      origins.allSatisfy({ $0.scheme == "https" && $0.host?.hasSuffix(".localhost") == true
                            && $0.port == origins[0].port && ($0.port ?? 0) > 1023 }),
      let data = try? Data(contentsOf: URL(fileURLWithPath: "anchor.der")),
      let ca = SecCertificateCreateWithData(nil, data as CFData)
else { exit(2) }
let browser = TestBrowser(ca: ca, urls: origins)
DispatchQueue.main.async { browser.open(origins[0]) }
// Wait for the first cookie before visiting the other origin.
DispatchQueue.global().async {
    guard readLine() == "next" else { exit(2) }
    DispatchQueue.main.async { browser.open(origins[1]) }
    _ = readLine()
    exit(0)
}
app.run()
