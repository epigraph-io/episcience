//! The systemd drop-in shipped for `episcience-worker.service` gives the
//! worker a directory that its own start check accepts.
//!
//! systemd creates `RuntimeDirectory=` below `%t` (`/run`), owned by the
//! unit's user, with `RuntimeDirectoryMode=`; the variable must name that same
//! directory, or the worker refuses to start.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use episcience_api::clients::workdir::{check_at_start, WORKDIR_VAR};

const DROP_IN: &str = "deploy/systemd/episcience-worker.service.d/claude-workdir.conf";

fn read(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The drop-in's lines without comments: its section headers and settings.
fn lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(['#', ';']))
        .collect()
}

/// Exactly these settings: the drop-in is laid over the installed unit, so a
/// user, a command or an environment file here would replace the operator's.
#[test]
fn the_drop_in_points_the_worker_at_its_runtime_directory() {
    let text = read(DROP_IN);
    let lines = lines(&text);
    let (section, settings) = lines.split_first().expect("the drop-in is not empty");
    assert_eq!(*section, "[Service]");
    let mut settings: Vec<(&str, &str)> = settings
        .iter()
        .map(|l| {
            l.split_once('=')
                .unwrap_or_else(|| panic!("no setting: {l}"))
        })
        .collect();
    settings.sort_unstable();
    let [("Environment", env), ("RuntimeDirectory", name), ("RuntimeDirectoryMode", mode)] =
        settings[..]
    else {
        panic!("other settings than the three expected: {settings:?}");
    };
    assert_eq!(env, format!("{WORKDIR_VAR}=%t/{name}"));

    // What systemd makes of the name and mode passes the worker's own check.
    let mode = u32::from_str_radix(mode, 8).expect("an octal mode");
    assert_eq!(mode & 0o077, 0, "only the worker's user may open it");
    let chmod = |dir: &Path, mode| {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).expect("chmod");
    };
    let run = tempfile::tempdir().expect("a stand-in for %t");
    chmod(run.path(), 0o755); // as `/run` is, whatever the umask
    let dir = run.path().join(name);
    std::fs::create_dir(&dir).expect("the runtime directory");
    chmod(&dir, mode);
    assert_eq!(check_at_start(Some(dir.display().to_string())), Ok(()));
}

/// The deploy guide names the file it tells the operator to install.
#[test]
fn the_deploy_guide_names_the_drop_in() {
    let guide = read("docs/deploy.md");
    let row = guide
        .lines()
        .find(|l| l.starts_with(&format!("| `{WORKDIR_VAR}` |")))
        .expect("the guide has a row for the variable");
    assert!(row.contains(DROP_IN), "{row}");
}
