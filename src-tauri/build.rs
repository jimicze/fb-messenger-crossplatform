fn main() {
    // Derive a human-readable build version for log identification.
    // `git describe --tags --long --dirty` yields e.g. "v1.5.7-3-gafc7ffe-dirty"
    // (tag + commits-since-tag + short-hash + dirty flag).  Falls back to
    // CARGO_PKG_VERSION when git is unavailable or the repo has no tags yet.
    let build_version = std::process::Command::new("git")
        .args(["describe", "--tags", "--long", "--dirty"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned())
        });

    println!("cargo:rustc-env=MESSENGERX_BUILD_VERSION={build_version}");
    // Rebuild when HEAD moves (commit, checkout) or refs change (tag, branch).
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/");

    // Declare every custom command in the app ACL manifest.
    //
    // Tauri 2.11.1+ enforces capability/ACL checks for IPC requests coming
    // from remote origins even when the app has no manifest.  Without this
    // list every `invoke()` from messenger.com is rejected with
    // "Command <name> not allowed by ACL": external links silently stop
    // opening, JS telemetry disappears and DOM unread detection goes dead.
    //
    // The manifest autogenerates `allow-<command>` / `deny-<command>`
    // permissions that are referenced from `capabilities/default.json`
    // (local pages) and `capabilities/remote-webview.json` (messenger.com /
    // facebook.com content).  Keep this list in sync with the
    // `generate_handler!` list in `src/lib.rs`; `lib.rs` has a regression
    // test that fails when a command is missing.
    let commands: &'static [&'static str] = &[
        "send_notification",
        "update_unread_count",
        "get_settings",
        "save_settings",
        "save_snapshot",
        "load_snapshot",
        "clear_all_data",
        "open_external",
        "fetch_link_preview",
        "get_link_previews_enabled",
        "set_zoom",
        "get_zoom",
        "check_for_update",
        "install_update",
        "set_autostart",
        "is_autostart_enabled",
        "js_log",
        "get_window_focused",
        "clear_last_messenger_url",
        "pick_save_path",
        "write_file_bytes",
        "save_dom_snapshot",
        "open_devtools",
        "open_popup",
    ];

    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(commands)),
    )
    .expect("failed to run tauri-build")
}
