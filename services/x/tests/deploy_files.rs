//! The shipped systemd units agree with the programs, the example configuration and the host. The
//! units run on the host and never in CI, so the tests read them as text.

#![allow(clippy::expect_used, reason = "assertions in a test binary")]

use std::path::Path;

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
