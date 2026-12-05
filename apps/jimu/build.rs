use std::fs;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=JIMU_GIT_SHA");

    let git_dir = Path::new("../../.git");
    let head_path = git_dir.join("HEAD");
    if head_path.is_file() {
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Ok(head) = fs::read_to_string(&head_path)
            && let Some(ref_rel) = head.trim().strip_prefix("ref: ")
        {
            let ref_path = git_dir.join(ref_rel);
            if ref_path.is_file() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
            let packed = git_dir.join("packed-refs");
            if packed.is_file() {
                println!("cargo:rerun-if-changed={}", packed.display());
            }
        }
    }

    let sha = std::env::var("JIMU_GIT_SHA")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(read_git_short_sha)
        .unwrap_or_default();

    println!("cargo:rustc-env=JIMU_GIT_SHA={sha}");
}

fn read_git_short_sha() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8(output.stdout).ok()?;
    let sha = sha.trim();
    if sha.is_empty() {
        None
    } else {
        Some(sha.to_owned())
    }
}
