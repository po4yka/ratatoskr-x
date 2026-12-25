//! The shipped systemd units agree with the programs, the example configuration and the host. The
//! units run on the host and never in CI, so the tests read them as text.

#![allow(clippy::expect_used, reason = "assertions in a test binary")]

use std::path::Path;

const UNIT: &str = "deploy/systemd/ratatoskr-x.service";
const SYNC_UNIT: &str = "deploy/systemd/ratatoskr-x-bookmarks.service";
const SYNC_TIMER: &str = "deploy/systemd/ratatoskr-x-bookmarks.timer";

fn shipped(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(path).expect("the deploy file ships")
}

/// Every value that `text` gives to `key`, split at white space.
fn values(text: &str, key: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='))
        .flat_map(str::split_whitespace)
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_service_unit_runs_with_the_shipped_configuration() {
    let unit = shipped(UNIT);
    let example = shipped("deploy/systemd/x.conf.example");
    assert_eq!(values(&unit, "ExecStart"), ["/usr/local/bin/ratatoskr-x"]);
    assert_eq!(values(&unit, "User"), ["ratatoskr-x"]);
    assert_eq!(values(&unit, "Group"), ["ratatoskr-x"]);
    assert_eq!(values(&unit, "SupplementaryGroups"), ["ratatoskr"]);
    assert_eq!(values(&unit, "EnvironmentFile"), ["/etc/ratatoskr/x.conf"]);
    let token = values(&example, "# RATATOSKR__PUBLIC_CAPTURE__BEARER_TOKEN_PATH").concat();
    assert_eq!(
        values(&unit, "ReadOnlyPaths"),
        [
            values(&example, "RATATOSKR__BUS__NKEY_SEED_PATH").concat(),
            format!("-{token}")
        ],
        "the service starts without the token"
    );
    assert_eq!(values(&unit, "PartOf"), ["ratatoskr.target"]);
    assert_eq!(values(&unit, "WantedBy"), ["ratatoskr.target"]);
}

#[test]
fn a_stop_is_clean_and_a_wrong_configuration_is_not_repeated() {
    let unit = shipped(UNIT);
    assert_eq!(values(&unit, "KillSignal"), ["SIGTERM"]);
    // The service gives its open work 15 seconds.
    assert_eq!(values(&unit, "TimeoutStopSec"), ["30s"]);
    assert_eq!(values(&unit, "Restart"), ["always"]);
    assert_eq!(values(&unit, "RestartPreventExitStatus"), ["78"]);
}

#[test]
fn the_shipped_user_is_the_one_of_both_units() {
    let entries = shipped("deploy/sysusers.d/ratatoskr-x.conf");
    let users: Vec<Vec<&str>> = entries
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| line.split_whitespace().take(3).collect())
        .collect();
    // `u` also creates the group of the same name. `-` leaves the number to the host.
    assert_eq!(users, [["u", "ratatoskr-x", "-"]]);
}

/// The release workflow refuses a binary that no unit starts, and a unit whose binary is missing.
#[test]
fn the_image_builds_exactly_the_binaries_of_the_units() {
    let mut started: Vec<String> = [UNIT, SYNC_UNIT]
        .iter()
        .filter_map(|unit| values(&shipped(unit), "ExecStart").first().cloned())
        .collect();
    started.sort();
    let dockerfile = shipped("Dockerfile");
    let words: Vec<&str> = dockerfile.split_whitespace().collect();
    let mut built: Vec<String> = words
        .windows(2)
        .filter_map(|pair| match pair {
            ["--bin", name] => Some(format!("/usr/local/bin/{name}")),
            _ => None,
        })
        .collect();
    built.sort();
    assert_eq!(built, started);
}

#[test]
fn the_sync_unit_runs_once_and_a_stop_is_no_crash() {
    let unit = shipped(SYNC_UNIT);
    assert_eq!(values(&unit, "Type"), ["oneshot"]);
    assert_eq!(
        values(&unit, "ExecStart"),
        ["/usr/local/bin/ratatoskr-x-bookmarks", "sync"]
    );
    // A limit, a failure of X and a step of the owner are answers. A wrong configuration (78) and
    // a local failure (1) are not.
    assert_eq!(values(&unit, "SuccessExitStatus"), ["75", "77"]);
    assert_eq!(
        values(&unit, "Restart"),
        Vec::<String>::new(),
        "a repeated run costs money"
    );
    assert_eq!(values(&unit, "User"), ["ratatoskr-x"]);
    assert_eq!(values(&unit, "SupplementaryGroups"), ["ratatoskr"]);
    assert_eq!(values(&unit, "EnvironmentFile"), ["/etc/ratatoskr/x.conf"]);
    // Only the timer starts it: neither the boot nor ratatoskr.target does.
    assert_eq!(values(&unit, "WantedBy"), Vec::<String>::new());
}

#[test]
fn the_sync_runs_once_inside_each_utc_day() {
    let timer = shipped(SYNC_TIMER);
    assert_eq!(values(&timer, "OnCalendar"), ["*-*-*", "21:17:00", "UTC"]);
    assert_eq!(values(&timer, "RandomizedDelaySec"), ["20min"]);
    assert_eq!(values(&timer, "Persistent"), ["true"]);
    assert_eq!(values(&timer, "WantedBy"), ["timers.target"]);
}
