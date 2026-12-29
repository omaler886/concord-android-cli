//! Extend the managed plan without maintaining a second copy of Smart.
use std::{
    env,
    fs::OpenOptions,
    io::{self, Write},
    process::{Command, Stdio},
};

const OVERLAY: &[&str] = &[
    "android-cli/USAGE.md",
    "android-cli/build.sh",
    "bins/desktop/src/main.rs",
    "bins/desktop/src/standalone.rs",
    "crates/engine/src/engine/tun.rs",
    "crates/engine/src/ops.rs",
    "crates/engine/src/tun.rs",
    "crates/net/src/sockets.rs",
    "crates/tun/Cargo.toml",
    "crates/tun/src/lib.rs",
    "crates/tun/src/route/android.rs",
    "crates/tun/src/route/mod.rs",
    "crates/tun/src/runner.rs",
];
const PAIRS: [(&str, &str); 2] = [("android-cli", "android-bare"), ("smart", "smart-bare")];

fn git(args: &[&str], input: &str) -> io::Result<String> {
    let mut child = Command::new("git")
        .args([
            "-c",
            "user.name=github-actions[bot]",
            "-c",
            "user.email=41898282+github-actions[bot]@users.noreply.github.com",
        ])
        .args(args)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git {} failed; review the branch before retrying",
            args[0]
        )));
    }
    String::from_utf8(out.stdout).map_err(io::Error::other)
}

fn oid(args: &[&str]) -> io::Result<String> {
    let s = git(args, "")?;
    let id = s.trim();
    if id.len() != 40 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("invalid commit or tree"));
    }
    Ok(id.to_owned())
}

fn validate(paths: &str) -> io::Result<()> {
    let names: Vec<_> = paths.split_terminator('\0').collect();
    if names != OVERLAY {
        return Err(io::Error::other(
            "unexpected standalone delta; review overlay",
        ));
    }
    Ok(())
}

fn plan(managed: &str, bare: &str) -> io::Result<(String, String)> {
    let base = oid(&["rev-parse", &format!("refs/heads/{managed}")])?;
    let old = oid(&["rev-parse", &format!("refs/remotes/origin/{bare}")])?;
    let next = if oid(&["merge-base", &old, &base])? == base {
        old.clone()
    } else {
        let tree = oid(&["merge-tree", "--write-tree", &old, &base])?;
        oid(&[
            "commit-tree",
            &tree,
            "-p",
            &old,
            "-p",
            &base,
            "-m",
            &format!("build(android): sync {managed} into {bare}"),
        ])?
    };
    validate(&git(
        &["diff", "--no-renames", "--name-only", "-z", &base, &next],
        "",
    )?)?;
    Ok((old, next))
}

fn main() -> io::Result<()> {
    let plans = [plan(PAIRS[0].0, PAIRS[0].1)?, plan(PAIRS[1].0, PAIRS[1].1)?];
    for path in OVERLAY.iter().filter(|p| **p != "android-cli/USAGE.md") {
        let blob = |n: usize| oid(&["rev-parse", &format!("{}:{path}", plans[n].1)]);
        if blob(0)? != blob(1)? {
            return Err(io::Error::other(format!("standalone drift in {path}")));
        }
    }
    let mut tx = String::new();
    let mut outputs = String::new();
    for ((_, name), (old, new)) in PAIRS.iter().zip(&plans) {
        tx.push_str(&format!(
            "verify refs/remotes/origin/{name} {old}\ncreate refs/heads/{name} {new}\n"
        ));
        outputs.push_str(&format!("{name}={new}\n"));
    }
    git(&["update-ref", "--stdin"], &tx)?;
    outputs.push_str(&format!("merged={}\n", plans.iter().any(|(a, b)| a != b)));
    print!("{outputs}");
    if let Some(path) = env::var_os("GITHUB_OUTPUT") {
        OpenOptions::new()
            .append(true)
            .open(path)?
            .write_all(outputs.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_reviewed_overlay_is_allowed() {
        let ok = OVERLAY.join("\0") + "\0";
        assert!(validate(&ok).is_ok());
        for path in [
            ".github/workflows/ci.yaml",
            "crates/group/src/smart/model.rs",
            "android-cli/SMART-NOTICES.txt",
        ] {
            assert!(validate(&format!("{ok}{path}\0")).is_err());
        }
        assert!(validate(&ok.replace("crates/tun/src/route/android.rs\0", "")).is_err());
    }
}
