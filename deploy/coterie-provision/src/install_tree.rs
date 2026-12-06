//! Who owns the install tree.
//!
//! Root runs what is in `/opt/coterie`: the update and restore scripts,
//! the binaries, the unit files that get copied into
//! `/etc/systemd/system`. If the account the server runs as owns any of
//! it, code execution as that account becomes root at the next update.
//! So the tree is `root:root` and not group- or world-writable, `.env`
//! is `root:coterie 0640`, and the service account keeps only what the
//! running service writes: its data directory (database and uploads)
//! and the backup directory. Those normally live outside the tree; when
//! one is inside it — the older `/opt/coterie/data` layout — it is left
//! exactly as it is.
//!
//! `deploy/set-ownership.sh` applies the same rules from shell, for the
//! paths that have no `coterie-provision` to hand. A change to one
//! belongs in the other.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use crate::fs_ops::FileSystem;
use crate::output::Output;
use crate::system::SystemCommand;

pub const SERVICE_ACCOUNT: &str = "coterie";

/// Where the backup unit's environment — `COTERIE_BACKUP_DIR` among it —
/// is configured (`EnvironmentFile=` in `coterie-backup.service`).
const BACKUP_ENV_FILE: &str = "/etc/default/coterie-backup";

/// What a release places at the top of the tree. A service-writable
/// path may not be, or sit under, any of these: on an install that
/// predates this module `.env` is writable by the service account, so
/// what it says about the data directory is a claim rather than a fact,
/// and a claim that `deploy/` is the data directory must not keep
/// `deploy/` writable.
const MANAGED: &[&str] = &[
    "coterie",
    "coterie.prev",
    "create_admin",
    "seed",
    "run.sh",
    "VERSION",
    ".env",
    ".env.example",
    "static",
    "migrations",
    "deploy",
    "templates",
    "config",
    "examples",
];

/// The directories among [`MANAGED`]. Their contents are served or
/// executed, so they are made readable whatever root's umask was when
/// they were placed.
const MANAGED_DIRS: &[&str] = &[
    "static",
    "migrations",
    "deploy",
    "templates",
    "config",
    "examples",
];

const MANAGED_BINARIES: &[&str] = &["coterie", "coterie.prev", "create_admin", "run.sh"];

/// What inside the install tree stays with the service account.
#[derive(Debug, PartialEq, Eq)]
pub enum Kept {
    /// These directories, each strictly inside the tree. Usually empty.
    Paths(Vec<PathBuf>),
    /// The service is configured to write to the install directory
    /// itself, so no part of the tree can be taken from it.
    WholeTree,
}

/// The last `KEY=value` assignment in an env file, quotes stripped.
fn env_value(contents: &str, key: &str) -> Option<String> {
    contents
        .lines()
        .rev()
        .find_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
            let value = line.strip_prefix(key)?.strip_prefix('=')?.trim();
            let unquoted = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            Some(unquoted.to_string())
        })
        .filter(|v| !v.is_empty())
}

/// `path` with `.` and `..` resolved by name alone. A relative path is
/// taken against `base`, the unit's `WorkingDirectory`.
fn lexically_absolute(base: &Path, path: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for component in base.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The directories inside `install_dir` that the running service writes
/// to, read from the same configuration the service and the backup unit
/// read.
pub fn kept<F: FileSystem + ?Sized>(fs: &F, install_dir: &Path) -> Kept {
    let read = |path: &Path, key: &str| -> Option<String> {
        if !fs.is_file(path) {
            return None;
        }
        env_value(&fs.read_to_string(path).ok()?, key)
    };
    let env = install_dir.join(".env");
    let candidates = [
        Some("data".to_string()),
        read(&env, "COTERIE__SERVER__DATA_DIR"),
        read(&env, "COTERIE__SERVER__UPLOADS_DIR"),
        read(Path::new(BACKUP_ENV_FILE), "COTERIE_BACKUP_DIR"),
    ];

    let mut paths: Vec<PathBuf> = Vec::new();
    for candidate in candidates.into_iter().flatten() {
        let path = lexically_absolute(install_dir, &candidate);
        if path == install_dir {
            return Kept::WholeTree;
        }
        let Ok(relative) = path.strip_prefix(install_dir) else {
            continue;
        };
        let top = relative.components().next().map(|c| c.as_os_str());
        if MANAGED.iter().any(|name| top == Some(OsStr::new(name))) {
            continue;
        }
        if fs.is_dir(&path) && !paths.contains(&path) {
            paths.push(path);
        }
    }
    Kept::Paths(paths)
}

/// The `find` expression that stops the walk at everything the walk must
/// leave alone: the kept directories, and `.env`, which has an owner of
/// its own.
fn skip_expression(install_dir: &Path, kept: &[PathBuf]) -> Vec<String> {
    let mut expr = vec![
        "(".to_string(),
        "-path".to_string(),
        install_dir.join(".env").to_string_lossy().into_owned(),
    ];
    for path in kept {
        expr.push("-o".to_string());
        expr.push("-path".to_string());
        expr.push(path.to_string_lossy().into_owned());
    }
    expr.push(")".to_string());
    expr.push("-prune".to_string());
    expr
}

fn run_or_warn<S, O>(sys: &S, output: &O, cmd: &str, args: &[&str])
where
    S: SystemCommand + ?Sized,
    O: Output,
{
    let failure = match sys.run(cmd, args) {
        Ok(out) if out.success() => return,
        Ok(out) => format!("exit {}: {}", out.status, out.stderr.trim()),
        Err(e) => format!("{e}"),
    };
    output.println(&format!(
        "WARNING: could not set install-tree ownership ({cmd} {}): {failure}",
        args.join(" ")
    ));
}

/// [`take_ownership`], then [`set_modes`]: the whole rule, for a tree
/// nothing is about to be written into.
pub fn normalize<S, F, O>(sys: &S, fs: &F, install_dir: &Path, output: &O)
where
    S: SystemCommand,
    F: FileSystem,
    O: Output,
{
    if take_ownership(sys, fs, install_dir, output) {
        set_modes(sys, fs, install_dir, output);
    }
}

/// Make the install tree root's, leaving the service account what
/// [`kept`] names, and remove any symlink sitting where the release
/// places a file.
///
/// The update calls this BEFORE it writes anything into the tree. On an
/// install made by an earlier release the tree still belongs to the
/// service account, and root writing into a directory someone else can
/// rearrange is how a planted link turns into a write anywhere on the
/// host.
///
/// Best-effort, and deliberately so: this runs with the service stopped,
/// where an error would strand the instance over a permission bit. A
/// step that fails is printed as a warning and [`nonconforming`] reports
/// what it left behind. Returns `false` when the tree was left alone
/// because the service is configured to write to all of it.
pub fn take_ownership<S, F, O>(sys: &S, fs: &F, install_dir: &Path, output: &O) -> bool
where
    S: SystemCommand,
    F: FileSystem,
    O: Output,
{
    let kept_paths = match kept(fs, install_dir) {
        Kept::Paths(paths) => paths,
        Kept::WholeTree => {
            output.println(&format!(
                "WARNING: the service is configured to write to {} itself; \
                 leaving the tree's ownership alone.",
                install_dir.display()
            ));
            return false;
        }
    };
    let dir = install_dir.to_string_lossy();
    let env = install_dir.join(".env");
    let env_s = env.to_string_lossy();
    let skip = skip_expression(install_dir, &kept_paths);
    let walk = |action: &[&str]| {
        let mut args: Vec<&str> = vec!["-H", dir.as_ref(), "-mindepth", "1"];
        args.extend(skip.iter().map(String::as_str));
        args.push("-o");
        args.extend_from_slice(action);
        run_or_warn(sys, output, "find", &args);
    };

    // The top first. Once the directory is root's, the service account
    // can no longer rename or replace anything directly inside it, which
    // is what makes the rest safe to run against a tree it used to own.
    run_or_warn(sys, output, "chown", &["root:root", dir.as_ref()]);
    run_or_warn(sys, output, "chmod", &["0755", dir.as_ref()]);

    // `.env`: owner and mode only, never its contents. `-type f` without
    // -H/-L is false for a symlink, so a link planted at this name does
    // not get whatever it points at handed to the service group.
    let env_owner = format!("root:{SERVICE_ACCOUNT}");
    run_or_warn(
        sys,
        output,
        "find",
        &[
            env_s.as_ref(),
            "-maxdepth",
            "0",
            "-type",
            "f",
            "-exec",
            "chown",
            env_owner.as_str(),
            "{}",
            "+",
            "-exec",
            "chmod",
            "0640",
            "{}",
            "+",
        ],
    );

    // -h: a symlink left in the tree is itself made root's; what it
    // points at, anywhere on the host, is not touched.
    walk(&["-exec", "chown", "-h", "root:root", "{}", "+"]);
    walk(&["!", "-type", "l", "-exec", "chmod", "go-w", "{}", "+"]);

    // A release places files and directories at these names, never
    // links. One that is a link was put there by whoever could write
    // the tree, and the next write to that name would follow it.
    let staging = ["coterie.new", "create_admin.new", "seed.new"];
    for name in MANAGED.iter().chain(&staging).filter(|n| **n != ".env") {
        let path = install_dir.join(name);
        if fs.is_symlink(&path) {
            match fs.remove_file(&path) {
                Ok(()) => output.println(&format!(
                    "Removed a symlink where the release places a file: {}",
                    path.display()
                )),
                Err(e) => output.println(&format!(
                    "WARNING: could not set install-tree ownership: {e:#}"
                )),
            }
        }
    }

    for path in &kept_paths {
        output.println(&format!(
            "Left to the {SERVICE_ACCOUNT} account (the service writes there): {}",
            path.display()
        ));
    }
    true
}

/// Make what the release placed readable and runnable, whatever root's
/// umask was when it was written: the service reads `static/` and runs
/// the binary as an account that no longer owns either.
pub fn set_modes<S, F, O>(sys: &S, fs: &F, install_dir: &Path, output: &O)
where
    S: SystemCommand,
    F: FileSystem,
    O: Output,
{
    for name in MANAGED_DIRS {
        let path = install_dir.join(name);
        if fs.is_dir(&path) {
            let path = path.to_string_lossy();
            run_or_warn(sys, output, "chmod", &["-R", "u=rwX,go=rX", path.as_ref()]);
        }
    }
    let scripts = fs
        .read_dir(&install_dir.join("deploy"))
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "sh"));
    let modes = MANAGED_BINARIES
        .iter()
        .map(|name| (install_dir.join(name), 0o755))
        .chain(scripts.map(|path| (path, 0o755)))
        .chain(
            ["VERSION", ".env.example"]
                .iter()
                .map(|name| (install_dir.join(name), 0o644)),
        );
    for (path, mode) in modes {
        if !fs.is_file(&path) {
            continue;
        }
        if let Err(e) = fs.chmod(&path, mode) {
            output.println(&format!(
                "WARNING: could not set install-tree ownership: {e:#}"
            ));
        }
    }
}

/// What about the tree's ownership is wrong, and the command that puts
/// it right. Empty on a conforming tree — and when the host could not be
/// asked, because a query that did not run proves nothing.
pub fn nonconforming(
    sys: &dyn SystemCommand,
    fs: &dyn FileSystem,
    install_dir: &Path,
) -> Vec<(String, String)> {
    let dir = install_dir.to_string_lossy();
    let script = install_dir.join("deploy/set-ownership.sh");
    let kept_paths = match kept(fs, install_dir) {
        Kept::Paths(paths) => paths,
        Kept::WholeTree => {
            return vec![(
                format!(
                    "the service is configured to write to {dir} itself, so the account it \
                     runs as owns what root runs at the next update."
                ),
                format!(
                    "move the data directory (COTERIE__SERVER__DATA_DIR) out of {dir}, \
                     then: sudo {}",
                    script.display()
                ),
            )];
        }
    };
    let mut found = Vec::new();

    let mut args: Vec<String> = vec!["-H".to_string(), dir.to_string()];
    args.extend(skip_expression(install_dir, &kept_paths));
    args.extend(
        [
            "-o", "(", "!", "-user", "root", "-o", "!", "-group", "root", "-o", "(", "!", "-type",
            "l", "-perm", "/022", ")", ")", "-print",
        ]
        .map(String::from),
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let wrong: Vec<String> = match sys.run("find", &args) {
        Ok(out) if out.success() => out
            .stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    if let Some(first) = wrong.first() {
        let others = match wrong.len() - 1 {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        let command = if fs.is_file(&script) {
            format!("sudo {}", script.display())
        } else {
            let keep: String = kept_paths
                .iter()
                .map(|p| format!(" -o -path {}", p.display()))
                .collect();
            format!(
                "sudo find {dir} -mindepth 1 \\( -path {dir}/.env{keep} \\) -prune \
                 -o -exec chown -h root:root {{}} + && sudo chown root:root {dir}"
            )
        };
        found.push((
            format!(
                "{first}{others} under {dir} not owned by root:root, or group/world-writable. \
                 Root runs what is in this tree; the {SERVICE_ACCOUNT} account must not be \
                 able to change it."
            ),
            command,
        ));
    }

    let env = install_dir.join(".env");
    if fs.is_file(&env) {
        let env_s = env.to_string_lossy();
        let state = sys
            .run("stat", &["-c", "%U:%G %a %F", env_s.as_ref()])
            .ok()
            .filter(|out| out.success())
            .map(|out| out.stdout.trim().to_string())
            .unwrap_or_default();
        if !state.is_empty() && !env_state_conforms(&state) {
            found.push((
                format!("{env_s} is {state}; expected root:{SERVICE_ACCOUNT} 640, a regular file."),
                format!("sudo chown root:{SERVICE_ACCOUNT} {env_s} && sudo chmod 0640 {env_s}"),
            ));
        }
    }
    found
}

/// `stat -c '%U:%G %a %F'` output for a `.env` only root can change and
/// only root and the service group can read.
fn env_state_conforms(state: &str) -> bool {
    let mut fields = state.splitn(3, ' ');
    let (Some(owner), Some(mode), Some(kind)) = (fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    let Ok(mode) = u32::from_str_radix(mode, 8) else {
        return false;
    };
    let owner_ok = owner == format!("root:{SERVICE_ACCOUNT}") || owner == "root:root";
    owner_ok && mode & 0o137 == 0 && kind.starts_with("regular")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::CaptureOutput;
    use crate::system::CommandOutput;
    use crate::test_support::{FakeFs, FakeSystem};

    const INSTALL: &str = "/opt/coterie";

    fn tree() -> FakeFs {
        let fs = FakeFs::new();
        fs.create_dir_all(Path::new(INSTALL)).unwrap();
        fs.create_dir_all(Path::new("/opt/coterie/deploy")).unwrap();
        fs.put(Path::new("/opt/coterie/coterie"), b"bin");
        fs.put(Path::new("/opt/coterie/deploy/backup.sh"), b"sh");
        fs.put(Path::new("/opt/coterie/.env"), b"A=1\n");
        fs
    }

    fn kept_in(fs: &FakeFs) -> Kept {
        kept(fs, Path::new(INSTALL))
    }

    fn stdout(text: &str) -> CommandOutput {
        CommandOutput {
            status: 0,
            stdout: text.to_string(),
            stderr: String::new(),
        }
    }

    fn find_calls(sys: &FakeSystem) -> Vec<Vec<String>> {
        sys.calls
            .borrow()
            .iter()
            .filter(|c| c.cmd == "find")
            .map(|c| c.args.clone())
            .collect()
    }

    #[test]
    fn an_install_with_its_data_outside_the_tree_keeps_nothing() {
        let fs = tree();
        fs.put(
            Path::new("/opt/coterie/.env"),
            b"COTERIE__SERVER__DATA_DIR=/var/lib/coterie\n",
        );
        assert_eq!(kept_in(&fs), Kept::Paths(vec![]));
    }

    #[test]
    fn the_legacy_data_directory_inside_the_tree_is_kept() {
        let fs = tree();
        fs.create_dir_all(Path::new("/opt/coterie/data")).unwrap();
        assert_eq!(
            kept_in(&fs),
            Kept::Paths(vec![PathBuf::from("/opt/coterie/data")])
        );
    }

    #[test]
    fn configured_directories_inside_the_tree_are_kept() {
        let fs = tree();
        for dir in ["/opt/coterie/var", "/opt/coterie/pics", "/opt/coterie/bak"] {
            fs.create_dir_all(Path::new(dir)).unwrap();
        }
        fs.put(
            Path::new("/opt/coterie/.env"),
            b"COTERIE__SERVER__DATA_DIR=/somewhere/else\n\
              export COTERIE__SERVER__DATA_DIR=\"./var/\"\n\
              COTERIE__SERVER__UPLOADS_DIR='/opt/coterie/x/../pics'\n",
        );
        fs.put(
            Path::new(BACKUP_ENV_FILE),
            b"COTERIE_BACKUP_DIR=/opt/coterie/bak\n",
        );
        assert_eq!(
            kept_in(&fs),
            Kept::Paths(vec![
                PathBuf::from("/opt/coterie/var"),
                PathBuf::from("/opt/coterie/pics"),
                PathBuf::from("/opt/coterie/bak"),
            ])
        );
    }

    #[test]
    fn a_data_directory_claimed_over_release_files_is_not_kept() {
        // .env is writable by the service account on an install that has
        // not been migrated yet. Believing it here would let that account
        // keep the scripts root runs.
        for claim in ["deploy", "/opt/coterie/deploy/x", "static", "coterie"] {
            let fs = tree();
            fs.create_dir_all(Path::new("/opt/coterie/deploy/x"))
                .unwrap();
            fs.create_dir_all(Path::new("/opt/coterie/static")).unwrap();
            fs.put(
                Path::new("/opt/coterie/.env"),
                format!("COTERIE__SERVER__DATA_DIR={claim}\n").as_bytes(),
            );
            assert_eq!(kept_in(&fs), Kept::Paths(vec![]), "claim: {claim}");
        }
    }

    #[test]
    fn a_data_directory_that_is_the_tree_keeps_all_of_it() {
        for claim in [".", "/opt/coterie", "/opt/coterie/data/.."] {
            let fs = tree();
            fs.put(
                Path::new("/opt/coterie/.env"),
                format!("COTERIE__SERVER__DATA_DIR={claim}\n").as_bytes(),
            );
            assert_eq!(kept_in(&fs), Kept::WholeTree, "claim: {claim}");
        }
    }

    #[test]
    fn normalize_makes_the_tree_roots_and_env_readable_by_the_service_group() {
        let fs = tree();
        fs.create_dir_all(Path::new("/opt/coterie/data")).unwrap();
        let sys = FakeSystem::new();
        let out = CaptureOutput::new();

        normalize(&sys, &fs, Path::new(INSTALL), &out);

        assert!(sys.called_with("chown", &["root:root", INSTALL]));
        let finds = find_calls(&sys);
        let env_call = finds
            .iter()
            .find(|args| args[0] == "/opt/coterie/.env")
            .expect(".env is handled by its own find");
        let env_call = env_call.join(" ");
        assert!(
            env_call.contains("-maxdepth 0 -type f")
                && env_call.contains("chown root:coterie {} +")
                && env_call.contains("chmod 0640 {} +"),
            "{env_call}"
        );
        let chown_walk = finds
            .iter()
            .map(|args| args.join(" "))
            .find(|args| args.contains("chown -h root:root"))
            .expect("the tree is walked");
        assert!(
            chown_walk.starts_with(
                "-H /opt/coterie -mindepth 1 ( -path /opt/coterie/.env -o -path /opt/coterie/data ) -prune -o"
            ),
            "the walk stops at .env and at the data directory: {chown_walk}"
        );
        assert!(
            out.contains("Left to the coterie account") && out.contains("/opt/coterie/data"),
            "{}",
            out.joined()
        );

        // The top of the tree is taken before anything is done inside it.
        let calls = sys.calls.borrow();
        let top = calls.iter().position(|c| c.cmd == "chown").unwrap();
        let first_find = calls.iter().position(|c| c.cmd == "find").unwrap();
        assert!(top < first_find);
    }

    #[test]
    fn normalize_never_gives_anything_to_the_service_account_but_env() {
        let fs = tree();
        let sys = FakeSystem::new();
        normalize(&sys, &fs, Path::new(INSTALL), &CaptureOutput::new());

        for call in sys.calls.borrow().iter() {
            let line = format!("{} {}", call.cmd, call.args.join(" "));
            if line.contains("coterie:") || line.contains(":coterie") {
                assert!(
                    call.args[0] == "/opt/coterie/.env" && line.contains("root:coterie"),
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn a_symlink_where_the_release_places_a_file_is_removed_not_followed() {
        let fs = tree();
        for planted in ["VERSION", "deploy", "coterie.new", ".env.example"] {
            fs.put_symlink(&Path::new(INSTALL).join(planted));
        }
        // Not the release's to place: an operator's own link stays.
        fs.put_symlink(Path::new("/opt/coterie/data"));
        fs.put_symlink(Path::new("/opt/coterie/.env"));
        let out = CaptureOutput::new();

        assert!(take_ownership(
            &FakeSystem::new(),
            &fs,
            Path::new(INSTALL),
            &out
        ));

        for planted in ["VERSION", "deploy", "coterie.new", ".env.example"] {
            assert!(
                !fs.is_symlink(&Path::new(INSTALL).join(planted)),
                "{planted} is still a link"
            );
            assert!(out.contains(&format!("/opt/coterie/{planted}")));
        }
        assert!(fs.is_symlink(Path::new("/opt/coterie/data")));
        assert!(
            fs.is_symlink(Path::new("/opt/coterie/.env")),
            ".env is never removed; the walk skips it and the check reports it"
        );
    }

    #[test]
    fn normalize_leaves_a_tree_the_service_writes_to_alone() {
        let fs = tree();
        fs.put(
            Path::new("/opt/coterie/.env"),
            b"COTERIE__SERVER__DATA_DIR=.\n",
        );
        let sys = FakeSystem::new();
        let out = CaptureOutput::new();

        normalize(&sys, &fs, Path::new(INSTALL), &out);

        assert_eq!(sys.calls.borrow().len(), 0);
        assert!(out.contains("leaving the tree's ownership alone"));
    }

    #[test]
    fn a_failed_step_is_a_warning_and_the_rest_still_runs() {
        let fs = tree();
        let sys = FakeSystem::new();
        sys.fail_cmd("chown");
        let out = CaptureOutput::new();

        normalize(&sys, &fs, Path::new(INSTALL), &out);

        assert!(out.contains("WARNING: could not set install-tree ownership"));
        assert!(sys.call_count("find") >= 3, "the walk still ran");
    }

    #[test]
    fn a_conforming_tree_has_no_findings() {
        let fs = tree();
        let sys = FakeSystem::new();
        sys.respond_to_cmd("stat", stdout("root:coterie 640 regular file\n"));
        assert!(nonconforming(&sys, &fs, Path::new(INSTALL)).is_empty());
    }

    #[test]
    fn paths_the_service_account_owns_are_named_with_the_fix() {
        let fs = tree();
        fs.put(Path::new("/opt/coterie/deploy/set-ownership.sh"), b"sh");
        let sys = FakeSystem::new();
        sys.respond_to_cmd(
            "find",
            stdout("/opt/coterie/coterie\n/opt/coterie/deploy\n/opt/coterie/deploy/backup.sh\n"),
        );

        let found = nonconforming(&sys, &fs, Path::new(INSTALL));
        assert_eq!(found.len(), 1);
        assert!(
            found[0].0.contains("/opt/coterie/coterie and 2 more")
                && found[0].0.contains("not owned by root:root"),
            "{}",
            found[0].0
        );
        assert_eq!(found[0].1, "sudo /opt/coterie/deploy/set-ownership.sh");
    }

    #[test]
    fn the_fix_is_spelled_out_when_the_release_has_no_script_for_it() {
        let fs = tree();
        fs.create_dir_all(Path::new("/opt/coterie/data")).unwrap();
        let sys = FakeSystem::new();
        sys.respond_to_cmd("find", stdout("/opt/coterie/coterie\n"));

        let command = nonconforming(&sys, &fs, Path::new(INSTALL)).remove(0).1;
        assert!(
            command.contains("-path /opt/coterie/.env -o -path /opt/coterie/data")
                && command.contains("chown -h root:root"),
            "{command}"
        );
    }

    #[test]
    fn the_ownership_query_skips_what_the_service_keeps() {
        let fs = tree();
        fs.create_dir_all(Path::new("/opt/coterie/data")).unwrap();
        let sys = FakeSystem::new();
        nonconforming(&sys, &fs, Path::new(INSTALL));

        let query = find_calls(&sys).remove(0).join(" ");
        assert!(
            query.starts_with(
                "-H /opt/coterie ( -path /opt/coterie/.env -o -path /opt/coterie/data ) -prune -o"
            ) && query.ends_with("-print"),
            "{query}"
        );
        assert!(
            !query.contains("-exec") && !query.contains("-delete"),
            "the check only looks: {query}"
        );
    }

    #[test]
    fn an_env_file_the_service_account_owns_is_a_finding() {
        for state in [
            "coterie:coterie 640 regular file",
            "root:coterie 644 regular file",
            "root:coterie 660 regular file",
            "root:staff 640 regular file",
            "root:root 777 symbolic link",
        ] {
            let fs = tree();
            let sys = FakeSystem::new();
            sys.respond_to_cmd("stat", stdout(&format!("{state}\n")));

            let found = nonconforming(&sys, &fs, Path::new(INSTALL));
            assert_eq!(found.len(), 1, "{state}");
            assert!(found[0].0.contains(state), "{}", found[0].0);
            assert!(found[0].1.contains("chown root:coterie /opt/coterie/.env"));
        }
    }

    #[test]
    fn a_stricter_env_file_is_not_a_finding() {
        for state in [
            "root:coterie 640 regular file",
            "root:coterie 600 regular file",
            "root:root 600 regular file",
            "root:coterie 440 regular empty file",
        ] {
            let fs = tree();
            let sys = FakeSystem::new();
            sys.respond_to_cmd("stat", stdout(&format!("{state}\n")));
            assert!(
                nonconforming(&sys, &fs, Path::new(INSTALL)).is_empty(),
                "{state}"
            );
        }
    }

    #[test]
    fn a_host_that_cannot_be_asked_yields_no_finding() {
        let fs = tree();
        let sys = FakeSystem::new();
        sys.fail_cmd("find");
        sys.fail_cmd("stat");
        assert!(nonconforming(&sys, &fs, Path::new(INSTALL)).is_empty());
    }

    #[test]
    fn a_tree_the_service_writes_to_is_a_finding() {
        let fs = tree();
        fs.put(
            Path::new("/opt/coterie/.env"),
            b"COTERIE__SERVER__DATA_DIR=/opt/coterie\n",
        );
        let found = nonconforming(&FakeSystem::new(), &fs, Path::new(INSTALL));
        assert_eq!(found.len(), 1);
        assert!(found[0].0.contains("write to /opt/coterie itself"));
    }
}
