//! Release authenticity on the consuming side.
//!
//! A release tarball's `.sha256` sits in the same release as the tarball,
//! so it proves the download is intact and nothing about who built it.
//! The release workflow records a build-provenance attestation for each
//! tarball; the bootstrap scripts check it with `gh attestation verify`
//! when there is a `gh` that can, and say plainly when there is not.
//!
//! `deploy/update.sh` and `deploy/provision.sh` are run here for real, to
//! the point where they hand off to the binary they downloaded: a temp
//! directory, a PATH holding only the tools they need, and stand-ins for
//! `curl` (serving a fixture release), `id` (they insist on root) and
//! `gh` (`tests/support/`). The hand-off itself execs a stub that records
//! that it ran — "the unverified binary was never executed" is the claim
//! under test. `coterie-provision update`'s own check is covered in
//! `deploy/coterie-provision/tests/update_flow.rs`.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;
use common::TempDir;

const TAG: &str = "v7.7.7";
const ASSET: &str = "coterie-provision-v7.7.7-x86_64-unknown-linux-musl.tar.gz";
const REPO: &str = "IndustriousKraken/coterie";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    fs::read_to_string(repo_root().join(relative)).unwrap_or_else(|e| panic!("{relative}: {e}"))
}

fn host_tool(name: &str) -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        })
        .unwrap_or_else(|| panic!("`{name}` is needed to run the deploy scripts"))
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A fixture release plus a PATH that holds only what the scripts use.
struct Sandbox {
    tmp: TempDir,
}

impl Sandbox {
    /// `gh`: which stand-in gh is installed (`tests/support/gh` modes),
    /// or `None` for a host with no gh at all.
    fn new(tag: &str, gh: Option<&str>) -> Self {
        let tmp = TempDir::new(tag);
        let sandbox = Self { tmp };
        let root = sandbox.tmp.path();

        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in [
            "tar",
            "gzip",
            "sha256sum",
            "mktemp",
            "rm",
            "basename",
            "cat",
            "cp",
            "sh",
            "bash",
            "python3",
        ] {
            symlink(host_tool(tool), bin.join(tool)).unwrap();
        }
        let support = repo_root().join("tests/support");
        symlink(support.join("release-curl"), bin.join("curl")).unwrap();
        symlink(support.join("root-id"), bin.join("id")).unwrap();
        if let Some(mode) = gh {
            symlink(support.join("gh"), bin.join("gh")).unwrap();
            fs::write(root.join("gh-mode"), mode).unwrap();
        }

        // The release: one tarball holding `coterie-provision`, and its
        // checksum, the way release.yml stages them.
        let release = root.join("release");
        let stage = root.join("stage");
        fs::create_dir_all(&release).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::copy(
            support.join("provision-stub"),
            stage.join("coterie-provision"),
        )
        .unwrap();
        let tar = Command::new("tar")
            .arg("-czf")
            .arg(release.join(ASSET))
            .arg("-C")
            .arg(&stage)
            .arg("coterie-provision")
            .output()
            .expect("tar");
        assert!(tar.status.success(), "{}", said(&tar));
        let sum = Command::new("sha256sum")
            .arg(ASSET)
            .current_dir(&release)
            .output()
            .expect("sha256sum");
        assert!(sum.status.success());
        fs::write(release.join(format!("{ASSET}.sha256")), sum.stdout).unwrap();
        fs::write(release.join("latest-tag"), TAG).unwrap();
        sandbox
    }

    fn run(&self, script: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let root = self.tmp.path();
        let mut command = Command::new(host_tool("bash"));
        command
            .arg(repo_root().join(script))
            .args(args)
            // Nothing of the developer's environment — a real GH_TOKEN
            // least of all.
            .env_clear()
            .env("PATH", root.join("bin"))
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("COTERIE_TEST_RELEASE_DIR", root.join("release"))
            .env("COTERIE_TEST_GH_LOG", root.join("gh.log"))
            .env("COTERIE_TEST_PROVISION_LOG", root.join("provision.log"));
        if let Ok(mode) = fs::read_to_string(root.join("gh-mode")) {
            command.env("COTERIE_TEST_GH_MODE", mode);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().expect("run the script")
    }

    /// The arguments the downloaded `coterie-provision` was exec'd with,
    /// or `None` if it never ran.
    fn handed_off(&self) -> Option<String> {
        fs::read_to_string(self.tmp.path().join("provision.log"))
            .ok()
            .map(|s| s.trim().to_string())
    }

    fn gh_calls(&self) -> Vec<String> {
        fs::read_to_string(self.tmp.path().join("gh.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn gh_verified_the_tarball(&self) -> bool {
        self.gh_calls().iter().any(|call| {
            call.starts_with("attestation verify /")
                && call.ends_with(&format!("/{ASSET} --repo {REPO}"))
        })
    }
}

fn notices(out: &Output) -> Vec<String> {
    said(out)
        .lines()
        .filter(|l| l.contains("NOT verified"))
        .map(str::to_string)
        .collect()
}

// ---------------------------------------------------------------------
// deploy/update.sh
// ---------------------------------------------------------------------

#[test]
fn update_verifies_the_attestation_when_gh_can() {
    let sandbox = Sandbox::new("auth-pass", Some("pass"));
    let out = sandbox.run("deploy/update.sh", &["--tag", "v1.2.3"], &[]);

    assert!(out.status.success(), "{}", said(&out));
    assert!(
        sandbox.gh_verified_the_tarball(),
        "{:?}",
        sandbox.gh_calls()
    );
    assert!(
        said(&out).contains(&format!("[update.sh] attestation verified: {ASSET}")),
        "{}",
        said(&out)
    );
    assert!(notices(&out).is_empty(), "{}", said(&out));
    assert_eq!(
        sandbox.handed_off().as_deref(),
        Some("update --tag v1.2.3"),
        "the verified binary is run, with the operator's flags"
    );
}

#[test]
fn update_refuses_a_tarball_whose_attestation_does_not_verify() {
    let sandbox = Sandbox::new("auth-fail", Some("fail"));
    let out = sandbox.run("deploy/update.sh", &[], &[]);

    assert!(!out.status.success(), "{}", said(&out));
    let text = said(&out);
    assert!(
        text.contains("is not attested as built by IndustriousKraken/coterie")
            && text.contains("no attestations found")
            && text.contains("COTERIE_ALLOW_UNATTESTED=1"),
        "the refusal says why, in gh's words, and what the override is: {text}"
    );
    assert_eq!(
        sandbox.handed_off(),
        None,
        "the downloaded binary must not be executed"
    );
}

#[test]
fn update_installs_an_unattested_release_only_when_told_to() {
    let sandbox = Sandbox::new("auth-override", Some("fail"));
    let out = sandbox.run(
        "deploy/update.sh",
        &[],
        &[("COTERIE_ALLOW_UNATTESTED", "1")],
    );

    assert!(out.status.success(), "{}", said(&out));
    assert!(
        said(&out).contains("WARNING") && said(&out).contains("NO valid attestation"),
        "{}",
        said(&out)
    );
    assert_eq!(sandbox.handed_off().as_deref(), Some("update"));
}

/// gh is not a requirement. Each way of not having a usable one keeps the
/// checksum check and prints one line saying authenticity was not
/// verified and how to enable it.
#[test]
fn update_without_a_usable_gh_proceeds_on_the_checksum_and_says_so() {
    for (gh, why) in [
        (None, "gh is not installed"),
        (Some("old"), "this gh has no 'attestation' command"),
        (Some("noauth"), "gh is not logged in to github.com"),
    ] {
        let sandbox = Sandbox::new("auth-unusable", gh);
        let out = sandbox.run("deploy/update.sh", &[], &[]);

        assert!(out.status.success(), "{why}: {}", said(&out));
        let lines = notices(&out);
        assert_eq!(lines.len(), 1, "{why}: one notice line: {lines:?}");
        assert!(
            lines[0].starts_with(&format!(
                "[update.sh] NOTICE: authenticity of {ASSET} NOT verified (checksum only): {why}."
            )) && lines[0].contains("gh auth login")
                && lines[0].contains("https://cli.github.com"),
            "{why}: {}",
            lines[0]
        );
        assert!(
            said(&out).contains(&format!("{ASSET}: OK")),
            "{why}: the checksum was still checked: {}",
            said(&out)
        );
        assert!(
            !sandbox.gh_verified_the_tarball(),
            "{why}: a gh that cannot check is not asked to"
        );
        assert_eq!(sandbox.handed_off().as_deref(), Some("update"), "{why}");
    }
}

#[test]
fn update_refuses_a_bad_checksum_whatever_gh_would_say() {
    let sandbox = Sandbox::new("auth-checksum", Some("pass"));
    let release = sandbox.tmp.path().join("release");
    let mut tarball = fs::read(release.join(ASSET)).unwrap();
    tarball.extend_from_slice(b"appended after the checksum was taken");
    fs::write(release.join(ASSET), tarball).unwrap();

    let out = sandbox.run("deploy/update.sh", &[], &[]);

    assert!(!out.status.success(), "{}", said(&out));
    assert!(sandbox.gh_calls().is_empty(), "{:?}", sandbox.gh_calls());
    assert_eq!(sandbox.handed_off(), None);
}

// ---------------------------------------------------------------------
// deploy/provision.sh
// ---------------------------------------------------------------------

fn debian_family_host() -> bool {
    let os = fs::read_to_string("/etc/os-release").unwrap_or_default();
    os.lines().any(|l| {
        (l.starts_with("ID=") || l.starts_with("ID_LIKE=")) && l.to_lowercase().contains("debian")
    })
}

#[test]
fn provision_checks_the_attestation_before_running_the_wizard() {
    if !debian_family_host() {
        eprintln!("skipping: provision.sh only runs on Debian-family hosts");
        return;
    }
    let args = ["--tag", TAG, "--no-prompt"];

    let refused = Sandbox::new("prov-fail", Some("fail"));
    let out = refused.run("deploy/provision.sh", &args, &[]);
    assert!(!out.status.success(), "{}", said(&out));
    assert!(said(&out).contains("is not attested"), "{}", said(&out));
    assert_eq!(refused.handed_off(), None, "the wizard must not run");

    let verified = Sandbox::new("prov-pass", Some("pass"));
    let out = verified.run("deploy/provision.sh", &args, &[]);
    assert!(out.status.success(), "{}", said(&out));
    assert!(verified.gh_verified_the_tarball());
    assert_eq!(
        verified.handed_off().as_deref(),
        Some("install --no-prompt")
    );

    let no_gh = Sandbox::new("prov-nogh", None);
    let out = no_gh.run("deploy/provision.sh", &args, &[]);
    assert!(out.status.success(), "{}", said(&out));
    let lines = notices(&out);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("[provision.sh] NOTICE: authenticity of"),
        "{}",
        lines[0]
    );
    assert_eq!(no_gh.handed_off().as_deref(), Some("install --no-prompt"));
}

// ---------------------------------------------------------------------
// The check itself, and where each script calls it
// ---------------------------------------------------------------------

/// `verify_release_authenticity() { ... }` as it appears in `script`.
fn check_function(script: &str) -> String {
    let text = read(script);
    let start = text
        .find("verify_release_authenticity() {\n")
        .unwrap_or_else(|| panic!("{script} defines no verify_release_authenticity"));
    let end = start + text[start..].find("\n}\n").expect("the function is closed") + 3;
    text[start..end].to_string()
}

#[test]
fn the_three_bootstrap_scripts_carry_the_same_check() {
    let update = check_function("deploy/update.sh");
    assert_eq!(update, check_function("deploy/provision.sh"));
    assert_eq!(update, check_function("deploy/release-deploy.sh"));
    assert!(update.contains(r#"gh attestation verify "$_asset" --repo "$REPO""#));
    for script in [
        "deploy/update.sh",
        "deploy/provision.sh",
        "deploy/release-deploy.sh",
    ] {
        assert!(
            read(script).contains(&format!("REPO=\"{REPO}\"\n")),
            "{script} verifies against this repository"
        );
    }
}

/// release-deploy.sh is `#!/bin/sh`, and its first-install path writes to
/// /opt/coterie, so it is not run here. Its copy of the check is — under
/// `sh`, which on Debian is dash.
#[test]
fn the_check_runs_under_posix_sh() {
    for (gh, allow, expect_ok, expect) in [
        (
            None,
            "0",
            true,
            "NOT verified (checksum only): gh is not installed",
        ),
        (
            Some("pass"),
            "0",
            true,
            "attestation verified: asset.tar.gz",
        ),
        (Some("fail"), "0", false, "refusing to use it"),
        (Some("fail"), "1", true, "NO valid attestation; continuing"),
        (
            Some("noauth"),
            "0",
            true,
            "gh is not logged in to github.com",
        ),
        (
            Some("old"),
            "0",
            true,
            "this gh has no 'attestation' command",
        ),
    ] {
        let sandbox = Sandbox::new("auth-posix", gh);
        let root = sandbox.tmp.path();
        let body = format!(
            "set -eu\nREPO=\"{REPO}\"\nAUTH_TAG=\"release-deploy.sh:\"\n{}\n\
             verify_release_authenticity \"$1\"\n",
            check_function("deploy/release-deploy.sh")
        );
        fs::write(root.join("check.sh"), body).unwrap();
        let mut command = Command::new(host_tool("sh"));
        command
            .arg(root.join("check.sh"))
            .arg(root.join("asset.tar.gz"))
            .env_clear()
            .env("PATH", root.join("bin"))
            .env("HOME", root)
            .env("COTERIE_TEST_GH_LOG", root.join("gh.log"))
            .env("COTERIE_ALLOW_UNATTESTED", allow);
        if let Some(mode) = gh {
            command.env("COTERIE_TEST_GH_MODE", mode);
        }
        let out = command.output().expect("sh");

        assert_eq!(
            out.status.success(),
            expect_ok,
            "gh={gh:?} allow={allow}: {}",
            said(&out)
        );
        assert!(
            said(&out).contains(expect),
            "gh={gh:?} allow={allow}: {}",
            said(&out)
        );
    }
}

#[test]
fn every_script_checks_before_it_unpacks_or_runs_what_it_downloaded() {
    for (script, unpack) in [
        ("deploy/update.sh", "tar -xzf \"$ASSET_NAME\""),
        ("deploy/provision.sh", "tar -xzf \"$ASSET_NAME\""),
        ("deploy/release-deploy.sh", "tar xzf \"$TARBALL\""),
    ] {
        let text = read(script);
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let position = |needle: &str| {
            lines
                .iter()
                .position(|l| l.starts_with(needle))
                .unwrap_or_else(|| panic!("{script} has no line starting `{needle}`"))
        };
        let checksum = position("sha256sum -c ");
        let verify = position("verify_release_authenticity \"$");
        let unpacked = position(unpack);
        assert!(
            checksum < verify && verify < unpacked,
            "{script}: checksum, then attestation, then unpack"
        );
    }
}
