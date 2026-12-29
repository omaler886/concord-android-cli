//! Refuse empty test selections and artefacts from another family.
use std::{env, fs, io, process::Command};

const SMART: &[&str] = &[
    "rejects_invalid_models",
    "suspicion_only_relaxes_the_download_limit",
    "data_bearing_flows_keep_only_explicit_restrictions_and_recovery",
    "silent_refresh_candidate_restores_only_a_valid_udp_winner",
    "status_and_target_exit_drive_the_next_pick",
];
const ROUTES: &[&str] = &[
    "only_acknowledged_steps_are_undone_in_reverse_order",
    "local_unmarked_traffic_has_no_fallback_and_no_forwarded_packet_matches",
    "ordinary_uplink_changes_and_conflicting_policies_are_distinguished",
    "recovery_requires_the_entire_signature",
    "kernel_snapshot_is_read_only_and_complete",
];

fn require_tests(log: &str, required: &[&str]) -> io::Result<()> {
    for name in required {
        let suffix = format!("::{name} ... ok");
        if !log
            .lines()
            .any(|line| line.starts_with("test ") && line.ends_with(&suffix))
        {
            return Err(io::Error::other(format!(
                "test missing or not passed: {name}"
            )));
        }
    }
    Ok(())
}

fn run(args: &[&str], required: &[&str]) -> io::Result<()> {
    let output = Command::new("cargo")
        .args(["test", "--locked", "--lib", "-p"])
        .args(args)
        .args(["--", "--format", "pretty", "--color", "never"])
        .stderr(std::process::Stdio::inherit())
        .output()?;
    let log = String::from_utf8_lossy(&output.stdout);
    print!("{log}");
    if !output.status.success() {
        return Err(io::Error::other("regression test failure"));
    }
    require_tests(&log, required)
}

fn label(variant: &str, sha: &str) -> io::Result<String> {
    if !matches!(
        variant,
        "android-cli" | "smart" | "android-bare" | "smart-bare"
    ) || sha.len() != 40
        || !sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(io::Error::other("invalid variant or revision"));
    }
    let family = if variant.starts_with("smart") {
        "Smart"
    } else {
        "CLI"
    };
    let mode = if variant.ends_with("-bare") {
        "bare-root"
    } else {
        "root"
    };
    Ok(format!("{family}-{}-{mode}", &sha[..12]))
}

fn main() -> io::Result<()> {
    let variant = env::var("VARIANT").map_err(io::Error::other)?;
    let sha = env::var("EXPECTED").map_err(io::Error::other)?;
    let version = label(&variant, &sha)?;
    match env::args().nth(1).as_deref() {
        Some("test") => {
            if variant.starts_with("smart") {
                run(&["concord-group"], SMART)?;
            }
            if variant.ends_with("-bare") {
                run(&["concord-tun", "route::android::"], ROUTES)?;
            }
        }
        Some("binary") => {
            let binary = fs::read("dist-android-cli/concord")?;
            if !binary
                .windows(version.len())
                .any(|w| w == version.as_bytes())
            {
                return Err(io::Error::other(format!("binary missing {version}")));
            }
            println!("Verified {version}");
        }
        _ => return Err(io::Error::other("expected test or binary")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_empty_ignored_or_failed() {
        for log in [
            "",
            "test probe::one ... ignored",
            "test probe::one ... FAILED",
        ] {
            assert!(require_tests(log, &["one"]).is_err());
        }
        assert!(require_tests("test probe::one ... ok", &["one"]).is_ok());
    }
    #[test]
    fn labels_are_disjoint() {
        let sha = "a".repeat(40);
        let labels: std::collections::HashSet<_> =
            ["android-cli", "smart", "android-bare", "smart-bare"]
                .into_iter()
                .map(|v| label(v, &sha).unwrap())
                .collect();
        assert_eq!(labels.len(), 4);
        assert!(label("unknown", &sha).is_err());
        assert!(label("smart", "abc").is_err());
    }
}
