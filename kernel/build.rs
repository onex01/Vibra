// Build metadata for `version`, `uname` and release artifacts.
//
// Значения попадают в ядро через env!() и пересобираются при изменении
// version.rs. Дату можно зафиксировать через SOURCE_DATE_EPOCH для
// воспроизводимых сборок.

use std::process::Command;

fn command_output(command: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(command).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    Some(text.trim().to_string())
}

fn main() {
    println!("cargo:rerun-if-changed=src/version.rs");
    // A checkout/commit need not change version.rs. Track the Git index and
    // refs as well so cargo does not retain the previous build identity.
    if let Some(dir) = command_output("git", &["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={}/HEAD", dir);
        println!("cargo:rerun-if-changed={}/index", dir);
        if let Some(refname) = command_output("git", &["symbolic-ref", "-q", "HEAD"]) {
            println!("cargo:rerun-if-changed={}/{}", dir, refname);
        }
    }
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");

    let date = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(epoch) if !epoch.is_empty() => command_output(
            "date",
            &["-u", "-d", &format!("@{}", epoch), "+%Y-%m-%d"],
        )
        .unwrap_or_else(|| String::from("unknown")),
        _ => command_output("date", &["-u", "+%Y-%m-%d"])
            .unwrap_or_else(|| String::from("unknown")),
    };

    let commit = command_output("git", &["rev-parse", "--short=12", "HEAD"])
        .unwrap_or_else(|| String::from("unknown"));
    let git_state = match command_output("git", &["status", "--porcelain", "--untracked-files=normal"]) {
        Some(status) if status.is_empty() => "clean",
        Some(_) => "dirty",
        None => "unknown",
    };
    let time = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(epoch) if !epoch.is_empty() => command_output(
            "date", &["-u", "-d", &format!("@{}", epoch), "+%H:%M:%S"],
        ),
        _ => command_output("date", &["-u", "+%H:%M:%S"]),
    }.unwrap_or_else(|| String::from("unknown"));

    let profile = std::env::var("PROFILE").unwrap_or_else(|_| String::from("unknown"));

    println!("cargo:rustc-env=VIBRA_BUILD_DATE={}", date);
    println!("cargo:rustc-env=VIBRA_BUILD_TIME={}", time);
    println!("cargo:rustc-env=VIBRA_GIT_COMMIT={}", commit);
    println!("cargo:rustc-env=VIBRA_GIT_STATE={}", git_state);
    println!("cargo:rustc-env=VIBRA_BUILD_PROFILE={}", profile);
}
