//! Who owns the install tree.
//!
//! Root runs what is in `/opt/coterie` — the update and restore scripts,
//! the binaries, the unit files it copies into `/etc/systemd/system` —
//! so the account the server runs as must not be able to write any of
//! it. `deploy/set-ownership.sh` is where the shell paths enforce that,
//! and it is run here for real against a temp tree: `chmod` actually
//! happens (the sandbox owns the files), and `chown` is a recording
//! stand-in (`tests/support/chown`), because a sandbox is not root.
//!
//! The rest reads the scripts and the staging workflow as text: a run
//! cannot reach a host, so "nothing hands the tree to the service
//! account" is a property of the files.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;
use common::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    fs::read_to_string(repo_root().join(relative)).unwrap_or_else(|e| panic!("{relative}: {e}"))
}

fn write(path: &Path, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).expect("parent dir");
    fs::write(path, "x").expect("write");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .permissions()
        .mode()
        & 0o7777
}

/// A tree the way an install made by an earlier release left it, plus
/// the scaffolding to run the script against it.
struct Sandbox {
    tmp: TempDir,
    tree: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        // The script resolves the tree to its physical path; do the same
        // so the expected paths below match on hosts where the temp dir
        // sits behind a symlink.
        let root = fs::canonicalize(tmp.path()).expect("canonical temp dir");
        let tree = root.join("opt-coterie");
        write(&tree.join("coterie"), 0o775);
        write(&tree.join("create_admin"), 0o700);
        write(&tree.join("VERSION"), 0o600);
        write(&tree.join(".env"), 0o664);
        write(&tree.join(".env.live"), 0o640);
        write(&tree.join("static/style.css"), 0o600);
        write(&tree.join("deploy/update.sh"), 0o644);
        write(&tree.join("deploy/coterie.service"), 0o666);
        write(&tree.join("local/notes"), 0o666);
        fs::set_permissions(tree.join("local"), fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(tree.join("static"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o775)).unwrap();

        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        symlink(repo_root().join("tests/support/chown"), bin.join("chown")).unwrap();
        Self { tmp, tree }
    }

    fn root(&self) -> PathBuf {
        fs::canonicalize(self.tmp.path()).unwrap()
    }

    fn run_with(&self, env: &[(&str, &str)]) -> Output {
        let path = format!(
            "{}:{}",
            self.root().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new("bash");
        command
            .arg(repo_root().join("deploy/set-ownership.sh"))
            .env("PATH", path)
            .env("COTERIE_INSTALL_DIR", &self.tree)
            .env("COTERIE_BACKUP_ENV_FILE", self.root().join("backup.env"))
            .env("COTERIE_TEST_CHOWN_LOG", self.root().join("chown.log"))
            .env("COTERIE_OWNERSHIP_ALLOW_NONROOT", "1");
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().expect("run set-ownership.sh")
    }

    fn run(&self) -> Output {
        self.run_with(&[])
    }

    /// What the script asked chown for, as `<flags> <owner> <path
    /// relative to the tree>` (`.` for the tree itself).
    fn chowned(&self) -> Vec<String> {
        let log = fs::read_to_string(self.root().join("chown.log")).unwrap_or_default();
        let prefix = format!("{}/", self.tree.display());
        log.lines()
            .map(|line| {
                line.replace(&prefix, "")
                    .replace(&self.tree.display().to_string(), ".")
            })
            .collect()
    }

    fn owner_of(&self, relative: &str) -> Vec<String> {
        self.chowned()
            .into_iter()
            .filter_map(|line| {
                let mut fields = line.splitn(3, ' ');
                let (_flags, owner, path) = (fields.next()?, fields.next()?, fields.next()?);
                (path == relative).then(|| owner.to_string())
            })
            .collect()
    }
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

// ---------------------------------------------------------------------
// deploy/set-ownership.sh
// ---------------------------------------------------------------------

#[test]
fn the_tree_becomes_roots_and_env_readable_by_the_service_group() {
    let sandbox = Sandbox::new("own-basic");
    let out = sandbox.run();
    assert!(out.status.success(), "{}", said(&out));

    assert_eq!(sandbox.owner_of("."), ["root:root"]);
    for path in [
        "coterie",
        "create_admin",
        "VERSION",
        ".env.live",
        "static",
        "static/style.css",
        "deploy",
        "deploy/update.sh",
        "deploy/coterie.service",
    ] {
        assert_eq!(sandbox.owner_of(path), ["root:root"], "{path}");
    }
    assert_eq!(sandbox.owner_of(".env"), ["root:coterie"]);

    // The top of the tree is taken first: after that the old owner can
    // no longer swap what the later steps are about to act on.
    assert_eq!(sandbox.chowned()[0], "- root:root .");

    let tree = &sandbox.tree;
    assert_eq!(mode(tree), 0o755);
    assert_eq!(mode(&tree.join(".env")), 0o640);
    assert_eq!(mode(&tree.join("coterie")), 0o755);
    assert_eq!(mode(&tree.join("create_admin")), 0o755);
    assert_eq!(mode(&tree.join("deploy/update.sh")), 0o755);
    assert_eq!(mode(&tree.join("deploy/coterie.service")), 0o644);
    assert_eq!(mode(&tree.join("VERSION")), 0o644);
    // Placed under a restrictive umask, and the service has to read them.
    assert_eq!(mode(&tree.join("static")), 0o755);
    assert_eq!(mode(&tree.join("static/style.css")), 0o644);
    // An operator's own files may hold secrets: they lose group/world
    // write and gain nothing.
    assert_eq!(mode(&tree.join(".env.live")), 0o640);
    assert_eq!(mode(&tree.join("local")), 0o755);
    assert_eq!(mode(&tree.join("local/notes")), 0o644);
    assert_eq!(sandbox.owner_of("local/notes"), ["root:root"]);
}

#[test]
fn running_it_twice_changes_nothing_more() {
    let sandbox = Sandbox::new("own-twice");
    assert!(sandbox.run().status.success());
    let modes = |sandbox: &Sandbox| -> Vec<u32> {
        [
            ".",
            ".env",
            "coterie",
            "static/style.css",
            "deploy/update.sh",
        ]
        .iter()
        .map(|p| mode(&sandbox.tree.join(p)))
        .collect()
    };
    let before = modes(&sandbox);
    let out = sandbox.run();
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(modes(&sandbox), before);
}

#[test]
fn a_data_directory_inside_the_tree_is_left_exactly_as_it_is() {
    let sandbox = Sandbox::new("own-data");
    let data = sandbox.tree.join("data");
    write(&data.join("coterie.db"), 0o660);
    write(&data.join("uploads/flyer.png"), 0o664);
    fs::set_permissions(&data, fs::Permissions::from_mode(0o770)).unwrap();
    // Named explicitly as well: the same directory by two routes.
    fs::write(
        sandbox.tree.join(".env"),
        "COTERIE__SERVER__DATA_DIR=\"./data\"\n",
    )
    .unwrap();

    let out = sandbox.run();
    assert!(out.status.success(), "{}", said(&out));

    for line in sandbox.chowned() {
        let path = line.rsplit(' ').next().unwrap();
        assert!(
            path != "data" && !path.starts_with("data/"),
            "the service's data was chowned: {line}"
        );
    }
    assert_eq!(mode(&data), 0o770);
    assert_eq!(mode(&data.join("coterie.db")), 0o660);
    assert_eq!(mode(&data.join("uploads/flyer.png")), 0o664);
    let left: Vec<String> = said(&out)
        .lines()
        .filter(|l| l.contains("left to the service account"))
        .map(str::to_string)
        .collect();
    assert_eq!(
        left,
        [format!(
            "[coterie-ownership] left to the service account: {}",
            data.display()
        )],
        "named once: {}",
        said(&out)
    );
    // Everything else still changes hands.
    assert_eq!(sandbox.owner_of("deploy/update.sh"), ["root:root"]);
}

#[test]
fn configured_data_upload_and_backup_directories_inside_the_tree_are_kept() {
    let sandbox = Sandbox::new("own-configured");
    let tree = &sandbox.tree;
    for dir in ["var", "pics", "bak"] {
        write(&tree.join(dir).join("file"), 0o664);
    }
    fs::write(
        tree.join(".env"),
        "COTERIE__SERVER__DATA_DIR=/somewhere/else\n\
         export COTERIE__SERVER__DATA_DIR=\"./var/\"\n\
         COTERIE__SERVER__UPLOADS_DIR='pics'\n",
    )
    .unwrap();
    fs::write(
        sandbox.root().join("backup.env"),
        format!("COTERIE_BACKUP_DIR={}\n", tree.join("bak").display()),
    )
    .unwrap();

    let out = sandbox.run();
    assert!(out.status.success(), "{}", said(&out));

    for line in sandbox.chowned() {
        let path = line.rsplit(' ').next().unwrap();
        for kept in ["var", "pics", "bak"] {
            assert!(
                path != kept && !path.starts_with(&format!("{kept}/")),
                "{kept} is the service's: {line}"
            );
        }
    }
    assert_eq!(mode(&tree.join("var/file")), 0o664);
    assert_eq!(sandbox.owner_of("coterie"), ["root:root"]);
}

/// On an install that has not been migrated yet, `.env` is writable by
/// the service account. Believing it when it names `deploy/` as the data
/// directory would leave that account the scripts root runs.
#[test]
fn a_data_directory_claimed_over_release_files_is_not_kept() {
    for claim in ["deploy", "./static", "{tree}/deploy"] {
        let sandbox = Sandbox::new("own-claim");
        let claim = claim.replace("{tree}", &sandbox.tree.display().to_string());
        fs::write(
            sandbox.tree.join(".env"),
            format!("COTERIE__SERVER__DATA_DIR={claim}\n"),
        )
        .unwrap();

        let out = sandbox.run();
        assert!(out.status.success(), "{claim}: {}", said(&out));
        assert_eq!(
            sandbox.owner_of("deploy/update.sh"),
            ["root:root"],
            "{claim}"
        );
        assert_eq!(
            sandbox.owner_of("static/style.css"),
            ["root:root"],
            "{claim}"
        );
        assert!(said(&out).contains("part of the release"), "{claim}");
    }
}

#[test]
fn a_tree_the_service_writes_to_is_refused_before_anything_changes() {
    for claim in [".", "{tree}"] {
        let sandbox = Sandbox::new("own-whole");
        let claim = claim.replace("{tree}", &sandbox.tree.display().to_string());
        fs::write(
            sandbox.tree.join(".env"),
            format!("COTERIE__SERVER__DATA_DIR={claim}\n"),
        )
        .unwrap();

        let out = sandbox.run();
        assert!(!out.status.success(), "{claim}: {}", said(&out));
        assert!(
            said(&out).contains("Move the data directory"),
            "{}",
            said(&out)
        );
        assert!(sandbox.chowned().is_empty(), "{claim}");
        assert_eq!(mode(&sandbox.tree), 0o775, "{claim}");
    }
}

/// `chown root:coterie` followed through a link would hand the service
/// group whatever the link points at — `/etc/shadow`, say — and the
/// account that could have planted the link is the one this script is
/// taking the tree away from.
#[test]
fn a_symlinked_env_is_refused_and_its_target_untouched() {
    let sandbox = Sandbox::new("own-symlink-env");
    let target = sandbox.root().join("shadow");
    write(&target, 0o600);
    fs::remove_file(sandbox.tree.join(".env")).unwrap();
    symlink(&target, sandbox.tree.join(".env")).unwrap();

    let out = sandbox.run();
    assert!(!out.status.success(), "{}", said(&out));
    assert!(said(&out).contains("is a symlink"), "{}", said(&out));
    assert_eq!(mode(&target), 0o600);
    assert!(
        !sandbox.chowned().iter().any(|l| l.contains("coterie")),
        "nothing was given to the service group: {:?}",
        sandbox.chowned()
    );
}

#[test]
fn a_symlink_in_the_tree_changes_hands_itself_and_its_target_does_not() {
    let sandbox = Sandbox::new("own-symlink");
    let target = sandbox.root().join("elsewhere");
    write(&target, 0o666);
    symlink(&target, sandbox.tree.join("deploy/link")).unwrap();

    let out = sandbox.run();
    assert!(out.status.success(), "{}", said(&out));
    assert!(
        sandbox
            .chowned()
            .contains(&"-h root:root deploy/link".to_string()),
        "the link is chowned with -h: {:?}",
        sandbox.chowned()
    );
    assert_eq!(mode(&target), 0o666, "what it points at is not chmodded");
}

#[test]
fn a_missing_service_group_stops_before_the_tree_is_walked() {
    let sandbox = Sandbox::new("own-nogroup");
    let out = sandbox.run_with(&[("COTERIE_TEST_CHOWN_REFUSE", "root:coterie")]);

    assert!(!out.status.success(), "{}", said(&out));
    assert!(
        said(&out).contains("does the group exist"),
        "{}",
        said(&out)
    );
    assert_eq!(sandbox.chowned(), ["- root:root ."]);
    assert_eq!(mode(&sandbox.tree.join(".env")), 0o664, ".env is as it was");
}

#[test]
fn it_refuses_to_run_without_root() {
    let sandbox = Sandbox::new("own-nonroot");
    let out = sandbox.run_with(&[("COTERIE_OWNERSHIP_ALLOW_NONROOT", "0")]);
    if Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| o.stdout.starts_with(b"0\n"))
    {
        eprintln!("skipping: running as root");
        return;
    }
    assert!(!out.status.success());
    assert!(said(&out).contains("must run as root"), "{}", said(&out));
    assert!(sandbox.chowned().is_empty());
}

// ---------------------------------------------------------------------
// The scripts and the staging workflow, as text
// ---------------------------------------------------------------------

/// Lines that do something: not blank, not a comment.
fn code_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

#[test]
fn no_script_gives_the_install_tree_to_the_service_account() {
    let install = read("deploy/install.sh");
    assert!(
        code_lines(&install).any(|l| l == r#"install -d -m 0755 -o root -g root "$APP_DIR""#),
        "install.sh creates /opt/coterie as root's"
    );
    assert!(
        code_lines(&install).any(|l| l.contains(r#"bash "$SCRIPT_DIR/set-ownership.sh""#)),
        "install.sh runs set-ownership.sh over whatever is already in the tree"
    );

    for script in [
        "deploy/install.sh",
        "deploy/release-deploy.sh",
        "deploy/update.sh",
        "deploy/provision.sh",
        "deploy/uninstall.sh",
    ] {
        for line in code_lines(&read(script)) {
            if !line.contains("chown") && !line.starts_with("install ") {
                continue;
            }
            let names_tree = ["$APP_DIR", "$INSTALL_DIR", "/opt/coterie"]
                .iter()
                .any(|t| line.contains(t));
            if !names_tree || line.starts_with("sudo ") || line.starts_with("echo ") {
                continue;
            }
            let to_service = ["coterie:coterie", "-o \"$USER_NAME\"", "$USER_NAME:"]
                .iter()
                .any(|o| line.contains(o));
            assert!(
                !to_service,
                "{script} gives part of the install tree to the service account: {line}"
            );
        }
    }
}

/// The data directory is the one thing the service account owns.
#[test]
fn the_data_directory_is_still_the_service_accounts() {
    let install = read("deploy/install.sh");
    for dir in ["\"$DATA_DIR\"", "\"$DATA_DIR/backups\""] {
        let line = format!(r#"install -d -m 0750 -o "$USER_NAME" -g "$GROUP_NAME" {dir}"#);
        assert!(code_lines(&install).any(|l| l == line), "{line}");
    }
    let restore = read("deploy/restore.sh");
    assert!(code_lines(&restore).any(|l| l
        == r#"chown -R "$SERVICE_USER:$SERVICE_USER" "$DB" "$UPLOADS_DIR" "$PRIVATE_UPLOADS_DIR""#));
}

#[test]
fn the_staging_deploy_never_owns_the_install_tree_as_anyone_but_root() {
    let workflow = read(".github/workflows/deploy.yml");
    let lines: Vec<&str> = code_lines(&workflow).collect();

    assert!(
        !lines.iter().any(|l| l.contains("chown -R")),
        "the tree is not chowned to the deploy user, nor to coterie"
    );
    // The runner's rsync writes to the deploy user's home, never to
    // /opt/coterie; root copies it into place from there.
    let transfers: Vec<&&str> = lines.iter().filter(|l| l.starts_with("rsync ")).collect();
    assert_eq!(transfers.len(), 1, "{transfers:?}");
    assert!(
        transfers[0].ends_with(r#""$REMOTE:coterie-incoming/""#),
        "{}",
        transfers[0]
    );
    let position = |needle: &str| {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("deploy.yml has no `{needle}`"))
    };
    let placed = position("sudo rsync -rpt --chown=root:root --chmod=u=rwX,go=rX");
    let owned = position("sudo /opt/coterie/deploy/set-ownership.sh");
    let unit = position("sudo install -m 0644 -o root -g root");
    let restarted = position("sudo systemctl restart coterie");
    assert!(
        placed < owned && owned < unit && unit < restarted,
        "place as root, fix what earlier deploys left, then install the unit and restart"
    );
}

/// `deploy/set-ownership.sh` and `coterie-provision update` enforce the
/// same rule from two languages. The part most likely to drift is the
/// list of names a "data directory" may not claim.
#[test]
fn the_script_and_the_updater_agree_on_what_a_release_places() {
    let between = |text: &str, open: &str, close: &str| -> Vec<String> {
        let start = text.find(open).unwrap_or_else(|| panic!("no `{open}`")) + open.len();
        let end = start + text[start..].find(close).expect("list is closed");
        text[start..end]
            .split(|c: char| c.is_whitespace() || c == ',' || c == '"')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    let script = read("deploy/set-ownership.sh");
    let updater = read("deploy/coterie-provision/src/install_tree.rs");

    let managed = between(&script, "MANAGED=(", ")");
    assert!(managed.contains(&"deploy".to_string()) && managed.contains(&".env".to_string()));
    assert_eq!(
        managed,
        between(&updater, "const MANAGED: &[&str] = &[", "];")
    );
    assert_eq!(
        between(&script, "MANAGED_DIRS=(", ")"),
        between(&updater, "const MANAGED_DIRS: &[&str] = &[", "];")
    );
}

/// OpenRC gives the service no filesystem sandbox, so on Alpine file
/// ownership is all that keeps the server out of what root runs.
#[test]
fn the_openrc_unit_warns_about_a_tree_root_does_not_own() {
    let unit = read("deploy/coterie.openrc");
    assert!(unit.contains(r#"if [ "$(stat -c %U "$path")" != root ]; then"#));
    assert!(unit.contains("/opt/coterie/deploy/set-ownership.sh"));
    // The data and log directories are the service's, as before.
    assert!(unit.contains("checkpath --directory --owner coterie:coterie --mode 0750"));
}
