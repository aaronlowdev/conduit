//! Emits the build metadata shown by `--version` / `-V`.
//!
//! rathole 0.5.0 used `vergen` 7 for this. The same information is gathered
//! here with the standard library only, under the same variable names.

use std::env;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Format seconds + nanos since the unix epoch as RFC 3339 in UTC
fn rfc3339(secs: u64, nanos: u32) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // Civil-from-days (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };

    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{nanos:09}+00:00")
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    for p in [".git/HEAD", ".git/index"] {
        if std::path::Path::new(p).exists() {
            println!("cargo:rerun-if-changed={p}");
        }
    }

    // Build
    let (secs, nanos) = match env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(v) => (v, 0),
        None => {
            let d = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            (d.as_secs(), d.subsec_nanos())
        }
    };
    println!(
        "cargo:rustc-env=VERGEN_BUILD_TIMESTAMP={}",
        rfc3339(secs, nanos)
    );
    println!(
        "cargo:rustc-env=VERGEN_BUILD_SEMVER={}",
        env::var("CARGO_PKG_VERSION").unwrap()
    );

    // Git. The variables are simply not set when git is unavailable.
    if let Some(v) = git(&["describe", "--tags", "--dirty=-dirty"]) {
        println!("cargo:rustc-env=VERGEN_GIT_SEMVER_LIGHTWEIGHT={v}");
    }
    if let Some(v) = git(&["rev-parse", "HEAD"]) {
        println!("cargo:rustc-env=VERGEN_GIT_SHA={v}");
    }
    if let Some(v) = git(&["log", "-1", "--format=%cI"]) {
        println!("cargo:rustc-env=VERGEN_GIT_COMMIT_TIMESTAMP={v}");
    }
    if let Some(v) = git(&["rev-parse", "--abbrev-ref", "HEAD"]) {
        println!("cargo:rustc-env=VERGEN_GIT_BRANCH={v}");
    }

    // Cargo
    println!(
        "cargo:rustc-env=VERGEN_CARGO_TARGET_TRIPLE={}",
        env::var("TARGET").unwrap()
    );
    println!(
        "cargo:rustc-env=VERGEN_CARGO_PROFILE={}",
        env::var("PROFILE").unwrap()
    );
    let mut features: Vec<String> = env::vars()
        .filter_map(|(k, _)| k.strip_prefix("CARGO_FEATURE_").map(|f| f.to_lowercase()))
        .collect();
    features.sort();
    println!(
        "cargo:rustc-env=VERGEN_CARGO_FEATURES={}",
        features.join(",")
    );
}
