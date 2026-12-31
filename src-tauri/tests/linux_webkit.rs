//! Integration guards for the Linux/WebKitGTK workarounds.
//!
//! The actual WebKitGTK code is target-gated (cfg target_os = "linux"), so it is
//! not compiled on macOS/Windows local test runs. These source assertions keep
//! the Linux hook, cookie-policy fix, and file-chooser replacement wired up and
//! visible in cross-platform CI until the Linux job compiles them.

const LIB: &str = include_str!("../src/lib.rs");
const LINUX_WEBKIT: &str = include_str!("../src/linux_webkit.rs");

#[test]
fn main_webview_applies_linux_webkit_workarounds() {
    assert!(
        LIB.contains(
            "#[cfg(target_os = \"linux\")]\n    linux_webkit::configure_webview(&webview);"
        ),
        "main webview setup must call linux_webkit::configure_webview on Linux"
    );
}

#[test]
fn linux_workarounds_allow_third_party_cookies_for_e2ee_iframe() {
    assert!(
        LINUX_WEBKIT.contains("set_itp_enabled(false)"),
        "Linux workaround must disable ITP so it cannot block third-party cookies"
    );
    assert!(
        LINUX_WEBKIT.contains("set_accept_policy(CookieAcceptPolicy::Always)"),
        "Linux workaround must set WebKitGTK cookie policy to Always (default blocks third-party cookies)"
    );
}

#[test]
fn linux_workarounds_replace_webkitgtk_file_chooser_with_all_files_fallback() {
    assert!(
        LINUX_WEBKIT.contains("connect_run_file_chooser"),
        "Linux workaround must intercept WebKitGTK's run-file-chooser signal"
    );
    assert!(
        LINUX_WEBKIT.contains("content_types_get_registered()"),
        "MIME classification must check the host's registered content types (on Unix content_type_from_mime_type never returns NULL)"
    );
    assert!(
        LINUX_WEBKIT
            .contains("all_requested_mime_types_known(&canonical_mime_types, &registered_types)"),
        "file chooser must classify requested MIME types against the registered types"
    );
    assert!(
        LINUX_WEBKIT.contains("patterns: vec![\"*\".to_string()]"),
        "file chooser filters must include an all-files (*) fallback"
    );
    assert!(
        LINUX_WEBKIT.contains("webkit_file_chooser_request_select_files"),
        "chosen paths must be handed back to the WebKit file chooser request"
    );
    assert!(
        LINUX_WEBKIT.contains("path.as_os_str().as_bytes()"),
        "native filename bytes must be preserved for non-UTF-8 Linux paths"
    );
    assert!(
        LINUX_WEBKIT.contains("request.cancel()"),
        "cancelled chooser must cancel the WebKit request"
    );
}
