//! Build inputs that arrive from outside the repository are pinned or
//! validated before they are used:
//!
//! - the Tailwind CLI binary is checked against a SHA-256 before `make`
//!   runs it, whether it was just downloaded or was already there;
//! - the release workflow takes the tag through the environment and
//!   refuses one that is not a version tag, instead of pasting it into
//!   script text;
//! - release builds use the committed `Cargo.lock`.
//!
//! And what leaves the repository is only what belongs in a release: the
//! tarball does not carry the `seed` binary.
//!
//! The Makefile and the workflow's version and staging steps are
//! exercised for real (`make`, `bash`); the rest is read as text.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

mod common;
use common::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    fs::read_to_string(repo_root().join(relative)).unwrap_or_else(|e| panic!("{relative}: {e}"))
}

fn write_executable(path: &Path, content: &str) {
    fs::write(path, content).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// A stand-in for the Tailwind binary. Running it leaves `ran` behind.
const IMPOSTOR: &str = "#!/bin/sh\ntouch ran\n";

/// A directory holding the project Makefile and nothing else.
fn makefile_sandbox(tag: &str) -> TempDir {
    let dir = TempDir::new(tag);
    fs::copy(repo_root().join("Makefile"), dir.path().join("Makefile")).expect("copy Makefile");
    fs::create_dir(dir.path().join("static")).expect("static dir");
    dir
}

fn make_css(dir: &Path, path_prefix: Option<&Path>) -> Output {
    let mut path = std::env::var("PATH").unwrap_or_default();
    if let Some(prefix) = path_prefix {
        path = format!("{}:{path}", prefix.display());
    }
    Command::new("make")
        .arg("css")
        .current_dir(dir)
        .env("PATH", path)
        .output()
        .expect("make is installed")
}

#[test]
fn make_does_not_run_a_tailwind_binary_that_fails_its_checksum() {
    let dir = makefile_sandbox("tailwind-existing");
    write_executable(&dir.path().join("tailwindcss"), IMPOSTOR);

    let out = make_css(dir.path(), None);

    assert!(!out.status.success(), "make must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not match the pinned SHA-256"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dir.path().join("ran").exists(), "the binary was executed");
}

#[test]
fn make_does_not_install_a_download_that_fails_its_checksum() {
    let dir = makefile_sandbox("tailwind-download");
    let bin = dir.path().join("fake-bin");
    fs::create_dir(&bin).expect("bin dir");
    // A `curl` that "downloads" the impostor to whatever `-o` names.
    write_executable(
        &bin.join("curl"),
        "#!/bin/sh\n\
         while [ $# -gt 0 ]; do\n\
         \x20 if [ \"$1\" = \"-o\" ]; then printf '#!/bin/sh\\ntouch ran\\n' > \"$2\"; fi\n\
         \x20 shift\n\
         done\n",
    );

    let out = make_css(dir.path(), Some(&bin));

    assert!(!out.status.success(), "make must fail");
    assert!(
        !dir.path().join("tailwindcss").exists(),
        "nothing installed"
    );
    assert!(!dir.path().join("tailwindcss.download").exists());
    assert!(
        !dir.path().join("ran").exists(),
        "the download was executed"
    );
}

#[test]
fn the_makefile_and_dockerfile_pin_the_same_tailwind_binaries() {
    let makefile = read("Makefile");
    let dockerfile = read("Dockerfile");
    let pin = |text: &str, name: &str| -> String {
        let line = text
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("{name} is pinned"));
        let hash = line
            .rsplit([' ', '='])
            .next()
            .unwrap_or_default()
            .to_string();
        assert!(
            hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()),
            "{name} is a SHA-256: {line}"
        );
        hash
    };

    assert_eq!(
        pin(&makefile, "TAILWIND_SHA256_linux-x64"),
        pin(&dockerfile, "TAILWIND_SHA256_AMD64=")
    );
    assert_eq!(
        pin(&makefile, "TAILWIND_SHA256_linux-arm64"),
        pin(&dockerfile, "TAILWIND_SHA256_ARM64=")
    );
    pin(&makefile, "TAILWIND_SHA256_macos-arm64");
    pin(&makefile, "TAILWIND_SHA256_macos-x64");

    let download = dockerfile
        .find("releases/download/v${TAILWIND_VERSION}")
        .unwrap();
    let verify = dockerfile
        .find("sha256sum -c -")
        .expect("Dockerfile verifies");
    let chmod = dockerfile
        .find("chmod +x /usr/local/bin/tailwindcss")
        .unwrap();
    assert!(
        download < verify && verify < chmod,
        "verified before it can run"
    );
}

/// Every `run:` script in a workflow, as (step name, script).
fn run_scripts(workflow: &str) -> Vec<(String, String)> {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let lines: Vec<&str> = workflow.lines().collect();
    let mut scripts = Vec::new();
    let mut step = String::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if let Some(name) = trimmed.strip_prefix("- name:") {
            step = name.trim().to_string();
        }
        if let Some(rest) = trimmed.strip_prefix("run:") {
            if rest.trim() == "|" {
                let block_indent = indent(line);
                let mut body = Vec::new();
                while i + 1 < lines.len()
                    && (lines[i + 1].trim().is_empty() || indent(lines[i + 1]) > block_indent)
                {
                    i += 1;
                    body.push(lines[i].trim_start());
                }
                scripts.push((step.clone(), body.join("\n")));
            } else {
                scripts.push((step.clone(), rest.trim().to_string()));
            }
        }
        i += 1;
    }
    scripts
}

#[test]
fn no_release_script_has_a_workflow_expression_pasted_into_it() {
    let scripts = run_scripts(&read(".github/workflows/release.yml"));
    assert!(scripts.len() >= 8, "the workflow's scripts were found");
    for (step, script) in scripts {
        assert!(
            !script.contains("${{"),
            "step '{step}' substitutes an expression into its script; pass it through env:"
        );
    }
}

#[test]
fn release_builds_use_the_committed_lockfile() {
    for (step, script) in run_scripts(&read(".github/workflows/release.yml")) {
        for line in script.lines().filter(|line| !line.starts_with('#')) {
            if line.contains("cargo build") || line.contains("cargo test") {
                assert!(line.contains("--locked"), "step '{step}': {line}");
            }
        }
    }
    for line in read("Dockerfile").lines() {
        if line.contains("cargo build") {
            assert!(line.contains("--locked"), "Dockerfile: {line}");
        }
    }
}

/// Run the release workflow's "Determine version" script the way the
/// runner does, and return (succeeded, what it wrote to GITHUB_OUTPUT).
fn determine_version(dir: &Path, input_tag: &str, github_ref: &str) -> (bool, String) {
    let script = run_scripts(&read(".github/workflows/release.yml"))
        .into_iter()
        .find(|(step, _)| step == "Determine version")
        .expect("the version step")
        .1;
    let output = dir.join(format!("output-{}", uuid::Uuid::new_v4()));
    fs::write(&output, "").expect("create output file");
    let status = Command::new("bash")
        .args(["--noprofile", "--norc", "-eo", "pipefail", "-c", &script])
        .current_dir(dir)
        .env("INPUT_TAG", input_tag)
        .env("GITHUB_REF", github_ref)
        .env("GITHUB_OUTPUT", &output)
        .output()
        .expect("bash is installed")
        .status;
    (
        status.success(),
        fs::read_to_string(&output).unwrap_or_default(),
    )
}

#[test]
fn the_release_workflow_accepts_version_tags() {
    let dir = TempDir::new("release-tag-ok");
    for tag in ["v1.2.3", "v1.2.3-rc.1", "v0.9.0-dev"] {
        let (ok, output) = determine_version(dir.path(), tag, "refs/heads/master");
        assert!(ok, "{tag}");
        assert!(output.contains(&format!("tag={tag}\n")), "{tag}: {output}");
    }

    let (ok, output) = determine_version(dir.path(), "", "refs/tags/v2.0.0");
    assert!(ok, "a pushed tag");
    assert!(output.contains("tag=v2.0.0\n"), "{output}");
}

#[test]
fn the_release_workflow_refuses_a_tag_that_is_not_a_version_tag() {
    let dir = TempDir::new("release-tag-refused");
    for tag in [
        "v1.0.0$(touch pwned)",
        "v1.0.0`touch pwned`",
        "v1.0.0;touch pwned",
        "v1.0.0\"; touch pwned; \"",
        "v1.0.0 extra",
        "v1.0.0\nv2.0.0",
        "1.0.0",
        "v",
    ] {
        let (ok, output) = determine_version(dir.path(), tag, "refs/heads/master");
        assert!(!ok, "{tag:?} must be refused");
        assert!(!output.contains("tag="), "{tag:?}: {output}");
    }

    let (ok, _) = determine_version(dir.path(), "", "refs/heads/master");
    assert!(!ok, "a branch name is not a version tag");
    assert!(
        !dir.path().join("pwned").exists(),
        "nothing in a tag was run"
    );
}

// ---------------------------------------------------------------------
// What a release ships
// ---------------------------------------------------------------------

/// `seed` fills a database with sample accounts whose passwords are
/// fixed and published in this repository. The release workflow's
/// staging script is run here against a build tree that HAS a seed
/// binary, and the tarball it produces must not.
#[test]
fn the_release_tarball_carries_no_seed_binary() {
    let dir = TempDir::new("release-stage");
    let root = dir.path();
    let built = root.join("target/x86_64-unknown-linux-musl/release");
    fs::create_dir_all(&built).expect("build dir");
    for binary in ["coterie", "create_admin", "seed", "coterie-provision"] {
        write_executable(&built.join(binary), "#!/bin/sh\n");
    }
    for (path, content) in [
        ("static/style.css", "css"),
        ("migrations/001_init.sql", "sql"),
        ("deploy/update.sh", "#!/usr/bin/env bash\n"),
        (".env.example", "COTERIE__SERVER__PORT=8080\n"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).expect("parent dir");
        fs::write(path, content).expect("write");
    }

    let script = run_scripts(&read(".github/workflows/release.yml"))
        .into_iter()
        .find(|(step, _)| step == "Stage release artifacts")
        .expect("the staging step")
        .1;
    let staged = Command::new("bash")
        .args(["--noprofile", "--norc", "-eo", "pipefail", "-c", &script])
        .current_dir(root)
        .env("TAG", "v9.9.9")
        .env("SHA", "abc1234")
        .output()
        .expect("bash is installed");
    assert!(
        staged.status.success(),
        "{}",
        String::from_utf8_lossy(&staged.stderr)
    );

    let listing = Command::new("tar")
        .arg("-tzf")
        .arg(root.join("dist/coterie-v9.9.9-x86_64-linux-musl.tar.gz"))
        .output()
        .expect("tar");
    assert!(listing.status.success());
    let members: Vec<String> = String::from_utf8_lossy(&listing.stdout)
        .lines()
        .map(|l| {
            l.trim_start_matches("coterie-v9.9.9-x86_64-linux-musl/")
                .to_string()
        })
        .collect();
    for expected in [
        "coterie",
        "create_admin",
        "VERSION",
        ".env.example",
        "static/style.css",
        "migrations/001_init.sql",
        "deploy/update.sh",
    ] {
        assert!(
            members.iter().any(|m| m == expected),
            "the tarball lacks {expected}: {members:?}"
        );
    }
    assert!(
        !members.iter().any(|m| m.contains("seed")),
        "the seed binary shipped: {members:?}"
    );

    // Not built for the release target either: the binaries are named.
    let build = run_scripts(&read(".github/workflows/release.yml"))
        .into_iter()
        .find(|(step, _)| step == "Build release binaries (musl-static)")
        .expect("the build step")
        .1;
    assert!(
        build.contains("--bin coterie --bin create_admin") && !build.contains("--bins"),
        "{build}"
    );
}

/// The first-install path places what the tarball carries by name, and
/// `seed` is not one of the names — including for an older tarball that
/// still has one.
#[test]
fn release_deploy_does_not_install_a_seed_binary() {
    let script = read("deploy/release-deploy.sh");
    let installs: Vec<&str> = script
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("install -m 0755 \"$STAGE_DIR/"))
        .collect();
    assert_eq!(
        installs,
        [
            r#"install -m 0755 "$STAGE_DIR/coterie"      "$INSTALL_DIR/coterie.new""#,
            r#"install -m 0755 "$STAGE_DIR/create_admin" "$INSTALL_DIR/create_admin.new""#,
        ]
    );
    for line in script.lines().filter(|l| !l.trim_start().starts_with('#')) {
        assert!(
            !line.contains("seed"),
            "release-deploy.sh still handles seed: {line}"
        );
    }
}
