//! Embeds the source commit in the binary, so `agent-mail version` decides
//! "is this rig's bin current" fleet-wide without ssh-ing into build history:
//! the recurring "still old bin" question had no machine-checkable answer.

// A build script never runs in the binary: the smol-preferring lint targets
// async gpui code and does not apply here (same reasoning as rig.rs's run()).
#[allow(clippy::disallowed_methods)]
fn main() {
    let stamp = std::process::Command::new("git")
        .args(["rev-parse", "--short=10", "HEAD"])
        .current_dir(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|hash| hash.trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=AGENT_MAIL_BUILD_COMMIT={stamp}");
    println!("cargo:rerun-if-changed=build.rs");
    // The stamp must follow HEAD, not this file: a rebuild after a pull
    // without a source change still has to pick up the new commit.
    println!("cargo:rerun-if-changed=.git/HEAD");
}
