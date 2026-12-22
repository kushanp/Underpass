use std::{path::Path, process::Command, time::SystemTime};

#[path = "src/date.rs"]
mod date;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/date.rs");
    println!("cargo::rerun-if-env-changed=SOURCE_DATE_EPOCH");
    // This file grows with every commit and checkout.
    if let Some(log) = git(&["rev-parse", "--git-path", "logs/HEAD"]) {
        if Path::new(&log).exists() {
            println!("cargo::rerun-if-changed={log}");
        }
    }
    let epoch = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(v) => v.trim().parse().expect("SOURCE_DATE_EPOCH is not a Unix time"),
        Err(_) => git(&["log", "-1", "--format=%ct"])
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .expect("the clock is before 1970")
                    .as_secs()
            }),
    };
    let [year, month, day, time] = date::parts(epoch);
    println!("cargo::rustc-env=UNDERPASS_VERSION={year}.{month}.{day}.{time}");
    println!("cargo::rustc-env=UNDERPASS_VERSION_DATE={year}.{month}.{day}");
    println!("cargo::metadata=version={year}.{month}.{day}.{time}");
}
