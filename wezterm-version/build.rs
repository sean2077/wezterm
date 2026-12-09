use std::path::{Path, PathBuf};

fn push_unique_existing(paths: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidate.exists() {
        return;
    }
    let resolved = candidate.canonicalize().unwrap_or(candidate);
    if !paths.contains(&resolved) {
        paths.push(resolved);
    }
}

fn push_ref_watch_paths(paths: &mut Vec<PathBuf>, git_dir: &Path, common_dir: &Path, name: &str) {
    let local = git_dir.join(name);
    if local.exists() {
        push_unique_existing(paths, local);
        return;
    }
    let shared = common_dir.join(name);
    if shared.exists() {
        push_unique_existing(paths, shared);
        return;
    }
    // When a branch ref is packed (or unborn), its loose ref file does not
    // exist yet. Watch the nearest existing ancestor under commondir (such as
    // `.git/refs/heads`) so creating that loose ref on the next commit still
    // invalidates the build script.
    let mut ancestor = shared.parent();
    while let Some(dir) = ancestor {
        if dir.exists() {
            push_unique_existing(paths, dir.to_path_buf());
            break;
        }
        if dir == common_dir {
            break;
        }
        ancestor = dir.parent();
    }
}

fn git_rerun_paths(repo: &git2::Repository) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let git_dir = repo.path();
    let common_dir = repo.commondir();

    push_unique_existing(&mut paths, git_dir.join("HEAD"));
    push_unique_existing(&mut paths, common_dir.join("packed-refs"));

    if let Ok(ref_head) = repo.find_reference("HEAD") {
        if let Some(target) = ref_head.symbolic_target() {
            push_ref_watch_paths(&mut paths, git_dir, common_dir, target);
        }
        if let Ok(resolved) = ref_head.resolve() {
            if let Some(name) = resolved.name() {
                push_ref_watch_paths(&mut paths, git_dir, common_dir, name);
            }
        }
    }

    paths
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    // If a file named `.tag` is present, we'll take its contents for the
    // version number that we report in wezterm -h.
    let mut ci_tag = String::new();
    if let Ok(tag) = std::fs::read("../.tag") {
        if let Ok(s) = String::from_utf8(tag) {
            ci_tag = s.trim().to_string();
            println!("cargo:rerun-if-changed=../.tag");
        }
    } else {
        // Otherwise we'll derive it from the git information

        if let Ok(repo) = git2::Repository::discover(".") {
            for path in git_rerun_paths(&repo) {
                println!("cargo:rerun-if-changed={}", path.display());
            }

            if let Ok(output) = std::process::Command::new("git")
                .args(&[
                    "-c",
                    "core.abbrev=8",
                    "show",
                    "-s",
                    "--format=%cd-%h",
                    "--date=format:%Y%m%d-%H%M%S",
                ])
                .output()
            {
                let info = String::from_utf8_lossy(&output.stdout);
                ci_tag = info.trim().to_string();
            }
        }
    }

    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());

    println!("cargo:rustc-env=WEZTERM_TARGET_TRIPLE={}", target);
    println!("cargo:rustc-env=WEZTERM_CI_TAG={}", ci_tag);
}
