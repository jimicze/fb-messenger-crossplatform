use std::path::Path;
use std::process::Command;

/// Runs the committed fake-DOM/timer harness that executes the real injected
/// `LINK_PREVIEW_SCRIPT` and `WINDOW_OPEN_OVERRIDE_SCRIPT` in Node's `vm`.
#[test]
fn link_preview_script_behavioral_harness_passes() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.join("..");
    let script = repo_root.join("scripts/test-link-preview.mjs");
    let output = Command::new("node")
        .arg(&script)
        .current_dir(&repo_root)
        .output()
        .expect("node must be installed to run the link preview behavioral harness");
    assert!(
        output.status.success(),
        "link preview harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("All 13 link preview scenarios passed."),
        "unexpected harness output:\n{stdout}"
    );
}
