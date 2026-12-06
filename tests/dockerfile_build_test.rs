//! The image build has to be able to load the Cargo workspace.
//!
//! The Dockerfile's dependency layer copies manifests, not sources, and
//! fabricates a stub for each target so cargo can compile the
//! dependencies alone. Cargo loads the whole workspace to build anything
//! in it, so that only works while the layer has every member's manifest
//! and a file for every target the manifests declare — which stopped
//! being true when `deploy/coterie-provision` joined the workspace, and
//! the image could no longer be built at all.
//!
//! Building the image is too slow for this suite. What is checked here is
//! the correspondence that broke: the manifests on one side, the
//! Dockerfile's copies and stubs on the other.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    fs::read_to_string(repo_root().join(relative)).unwrap_or_else(|e| panic!("{relative}: {e}"))
}

/// The Dockerfile's instructions, comments dropped and continuation
/// lines joined, so one instruction is one string.
fn instructions() -> Vec<String> {
    let mut joined = String::new();
    for line in read("Dockerfile").lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        match trimmed.strip_suffix('\\') {
            Some(head) => {
                joined.push_str(head);
                joined.push(' ');
            }
            None => {
                joined.push_str(trimmed);
                joined.push('\n');
            }
        }
    }
    joined
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect()
}

/// Workspace members other than the root package.
fn workspace_members() -> Vec<String> {
    let manifest = read("Cargo.toml");
    let line = manifest
        .lines()
        .find(|l| l.trim_start().starts_with("members"))
        .expect("the root manifest is a workspace");
    let members: Vec<String> = line
        .split('"')
        .skip(1)
        .step_by(2)
        .filter(|m| *m != ".")
        .map(str::to_string)
        .collect();
    assert!(
        !members.is_empty(),
        "expected workspace members besides the root: {line}"
    );
    members
}

/// Every `path = "..."` a manifest gives a target.
fn target_paths(manifest: &str) -> Vec<String> {
    manifest
        .lines()
        .filter_map(|l| l.trim().strip_prefix("path = \""))
        .filter_map(|l| l.strip_suffix('"'))
        .map(str::to_string)
        .collect()
}

/// The names of a manifest's `[[test]]` targets, which have no `path`
/// and so resolve to `tests/<name>.rs`. Read more loosely than the
/// Dockerfile's sed does, so a manifest the sed would misread shows up
/// as a disagreement between the two.
fn test_targets(manifest: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_test = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_test = line == "[[test]]";
        } else if in_test {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim() == "name" {
                    names.push(value.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    names
}

fn dependency_layer() -> String {
    let all = instructions();
    let build = all
        .iter()
        .position(|i| i.starts_with("RUN ") && i.contains("cargo build"))
        .expect("the Dockerfile builds with cargo");
    all[..=build].join("\n")
}

#[test]
fn the_dependency_layer_has_every_workspace_members_manifest() {
    let layer = dependency_layer();
    assert!(layer.contains("COPY Cargo.toml Cargo.lock ./"), "{layer}");
    for member in workspace_members() {
        let copy = format!("COPY {member}/Cargo.toml ./{member}/Cargo.toml");
        assert!(
            layer.contains(&copy),
            "cargo cannot load the workspace without {member}'s manifest — the \
             Dockerfile needs `{copy}` before its first `cargo build`"
        );
    }
}

#[test]
fn every_target_the_manifests_declare_has_a_stub_in_the_dependency_layer() {
    let layer = dependency_layer();
    let stubbed = |path: &str| layer.contains(&format!("> {path} "));

    for path in target_paths(&read("Cargo.toml")) {
        assert!(stubbed(&path), "no stub for the root's {path}");
    }
    for member in workspace_members() {
        let manifest = read(&format!("{member}/Cargo.toml"));
        for path in target_paths(&manifest) {
            let path = format!("{member}/{path}");
            assert!(stubbed(&path), "no stub for {path}");
        }

        // `[[test]]` targets are stubbed by a loop over the names a sed
        // expression pulls out of the manifest. Run that expression for
        // real: a manifest reformatted so that it no longer matches would
        // otherwise only show up as a failed image build.
        let declared = test_targets(&manifest);
        if declared.is_empty() {
            continue;
        }
        let dockerfile = read("Dockerfile");
        let start = dockerfile.find("sed -n '").expect("the stub loop") + "sed -n '".len();
        let expression = &dockerfile[start..start + dockerfile[start..].find('\'').unwrap()];
        let out = Command::new("sed")
            .arg("-n")
            .arg(expression)
            .arg(repo_root().join(&member).join("Cargo.toml"))
            .output()
            .expect("sed");
        let found: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            found, declared,
            "the Dockerfile's stub loop and {member}'s [[test]] targets disagree"
        );
        assert!(
            layer.contains(&format!("> \"{member}/tests/$t.rs\";")),
            "the loop writes each stub where cargo looks for the target"
        );
        for name in &declared {
            assert!(
                repo_root()
                    .join(&member)
                    .join(format!("tests/{name}.rs"))
                    .is_file(),
                "{member}: [[test]] {name} is expected at tests/{name}.rs"
            );
        }
    }
}

#[test]
fn the_build_is_locked_and_builds_only_the_server() {
    for instruction in instructions() {
        if instruction.contains("cargo build") {
            assert!(
                instruction.contains("cargo build --release --locked --bin coterie"),
                "{instruction}"
            );
        }
    }
}

/// The css-builder stage holds only `input.css` and the stylesheet it
/// generates. Copying its `static/` as the image's whole static tree
/// shipped an image with no JavaScript.
#[test]
fn the_runtime_image_gets_the_whole_static_tree_and_owns_none_of_it() {
    let all = instructions();
    let position = |needle: &str| {
        all.iter()
            .position(|i| i == needle)
            .unwrap_or_else(|| panic!("the Dockerfile has no `{needle}`"))
    };
    let tree = position("COPY static /app/static");
    let css = position("COPY --from=css-builder /work/static/style.css /app/static/style.css");
    assert!(
        tree < css,
        "the generated stylesheet goes over the copied tree"
    );
    assert!(
        fs::read_dir(repo_root().join("static/js"))
            .expect("static/js exists")
            .next()
            .is_some(),
        "static/js is what the copy is for"
    );

    // /app is root's, like /opt/coterie on a host; the server writes to
    // /data only.
    for instruction in &all {
        assert!(
            !instruction.contains("--chown=coterie"),
            "the image gives the service account part of /app: {instruction}"
        );
    }
    assert!(
        all.iter()
            .any(|i| i.ends_with("chown coterie:coterie /data")),
        "the data directory is the service account's"
    );
    assert!(all.contains(&"USER coterie".to_string()));
}
