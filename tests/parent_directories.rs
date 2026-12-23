//! Runs the binary to check how it treats the parents of the output directory.

use std::{fs, path::Path, process::Command};

fn test_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("esp-generate-parents-test-")
        .tempdir()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed");
}

/// Generates the project `p` in `output_path`, relative to `dir`, and returns stdout.
fn generate(dir: &Path, output_path: &str) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_esp-generate"));
    command
        .args(["--headless", "-o", "esp32c6", "-O", output_path, "p"])
        .current_dir(dir);
    if cfg!(feature = "update-informer") {
        command.arg("--skip-update-check");
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn a_project_outside_git_gets_a_repository() {
    let dir = test_dir();
    let stdout = generate(dir.path(), ".");
    assert!(dir.path().join("p/.git").is_dir());
    assert!(!stdout.contains("files found in parent directories"));
}

#[test]
fn a_relative_output_path_sees_the_parents_of_the_current_directory() {
    let dir = test_dir();
    git(dir.path(), &["init", "-q"]);
    fs::create_dir(dir.path().join(".cargo")).unwrap();
    fs::write(dir.path().join(".cargo/config.toml"), "").unwrap();
    let current_dir = dir.path().join("firmware");
    fs::create_dir(&current_dir).unwrap();

    let stdout = generate(&current_dir, ".");
    assert!(current_dir.join("p/Cargo.toml").exists());
    assert!(!current_dir.join("p/.git").exists());
    assert!(stdout.contains("files found in parent directories"));
}

#[test]
fn a_linked_worktree_is_a_git_repository() {
    let dir = test_dir();
    let main = dir.path().join("main");
    fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(
        &main,
        &["commit", "-q", "--no-verify", "--allow-empty", "-m", "t"],
    );
    git(&main, &["worktree", "add", "-q", "--detach", "../linked"]);
    let linked = dir.path().join("linked");
    assert!(linked.join(".git").is_file());

    generate(&linked, ".");
    assert!(linked.join("p/Cargo.toml").exists());
    assert!(!linked.join("p/.git").exists());
}
