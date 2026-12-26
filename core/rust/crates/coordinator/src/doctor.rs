//! Toolchain version/compatibility probe for `hope doctor` (docs/ANDROID-TOOLCHAIN.md).
//!
//! Read-only: executes only version queries (`java -version`, `gradle --version`,
//! `flutter --version`) and inspects paths; never installs or mutates toolchains.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use hope_adapters::ToolchainOverrides;
use serde_json::{json, Value};

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn is_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn command_output(program: &Path, args: &[&str]) -> (bool, Option<String>, Option<String>) {
    match Command::new(program).args(args).output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let ok = out.status.success();
            let text = if stdout.is_empty() { stderr } else if stderr.is_empty() { stdout } else { format!("{stdout}\n{stderr}") };
            (ok, Some(program.display().to_string()), Some(text.chars().take(400).collect()))
        }
        Err(_) => (false, Some(program.display().to_string()), None),
    }
}

fn first_line(text: &str) -> Option<String> {
    text.lines().map(str::trim).find(|line| !line.is_empty()).map(|line| line.chars().take(200).collect())
}

fn parse_java_major(text: &str) -> Option<u32> {
    let marker = "version \"";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let version: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let mut parts = version.split('.');
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
}

fn sdk_report(overrides: &ToolchainOverrides) -> Value {
    let mut candidates: Vec<(PathBuf, &str)> = Vec::new();
    if let Some(sdk) = &overrides.android_sdk {
        candidates.push((sdk.clone(), "--android-sdk"));
    }
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(value) = env::var_os(var).filter(|v| !v.is_empty()) {
            candidates.push((PathBuf::from(value), var));
        }
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        candidates.push((PathBuf::from(home).join("android-sdk"), "$HOME/android-sdk"));
    }
    let selected = candidates.into_iter().find(|(path, _)| path.is_dir());
    let Some((sdk, origin)) = selected else {
        return json!({
            "found": false, "path": null, "origin": null, "compatible": false,
            "platforms": [], "build_tools": [], "missing": ["Android SDK directory"],
        });
    };
    let mut platforms = Vec::new();
    if let Ok(entries) = fs::read_dir(sdk.join("platforms")) {
        for entry in entries.flatten() {
            if entry.path().join("android.jar").is_file() {
                platforms.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    platforms.sort();
    let mut build_tools = Vec::new();
    if let Ok(entries) = fs::read_dir(sdk.join("build-tools")) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if is_executable(&dir.join("apksigner")) && is_file(&dir.join("aapt2")) && is_executable(&dir.join("d8")) {
                build_tools.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    build_tools.sort();
    let platform36 = sdk.join("platforms/android-36/android.jar").is_file();
    let bt36 = build_tools.iter().any(|v| v == "36.0.0");
    let apksigner = overrides
        .apksigner
        .clone()
        .or_else(|| env::var_os("HOPE_APKSIGNER").filter(|v| !v.is_empty()).map(PathBuf::from))
        .or_else(|| {
            build_tools
                .iter()
                .rev()
                .map(|v| sdk.join("build-tools").join(v).join("apksigner"))
                .find(|p| is_executable(p))
        });
    let mut missing = Vec::new();
    if !platform36 {
        missing.push("platforms/android-36/android.jar");
    }
    if !bt36 {
        missing.push("build-tools/36.0.0 (apksigner/aapt2/d8)");
    }
    if apksigner.as_ref().map(|p| is_executable(p)).unwrap_or(false) == false {
        missing.push("apksigner executable");
    }
    json!({
        "found": true,
        "path": sdk.display().to_string(),
        "origin": origin,
        "platforms": platforms,
        "build_tools": build_tools,
        "apksigner": apksigner.as_ref().map(|p| p.display().to_string()),
        "compatible": missing.is_empty(),
        "missing": missing,
    })
}

fn jdk_report(overrides: &ToolchainOverrides) -> Value {
    let home = overrides
        .jdk_home
        .clone()
        .or_else(|| env::var_os("JAVA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from));
    let java = home
        .as_ref()
        .map(|h| h.join("bin/java"))
        .filter(|p| is_executable(p))
        .or_else(|| find_on_path("java"));
    let jarsigner = overrides
        .jarsigner
        .clone()
        .or_else(|| env::var_os("HOPE_JARSIGNER").filter(|v| !v.is_empty()).map(PathBuf::from))
        .or_else(|| home.as_ref().map(|h| h.join("bin/jarsigner")).filter(|p| is_executable(p)))
        .or_else(|| find_on_path("jarsigner"));
    let Some(java) = java else {
        return json!({
            "found": false, "home": home.as_ref().map(|p| p.display().to_string()),
            "java": null, "version": null, "major": null, "compatible": false,
            "jarsigner": jarsigner.as_ref().map(|p| p.display().to_string()),
            "missing": ["java executable"],
        });
    };
    let (ok, _path, text) = command_output(&java, &["-version"]);
    let text = text.unwrap_or_default();
    let major = parse_java_major(&text);
    let version = first_line(&text);
    let jarsigner_ok = jarsigner.as_ref().map(|p| is_executable(p)).unwrap_or(false);
    let major_ok = major.map(|m| m >= 17).unwrap_or(false);
    let mut missing = Vec::new();
    if !ok || major.is_none() {
        missing.push("java -version output");
    }
    if !major_ok {
        missing.push("JDK 17+");
    }
    if !jarsigner_ok {
        missing.push("jarsigner executable");
    }
    json!({
        "found": true,
        "home": home.as_ref().map(|p| p.display().to_string()),
        "java": java.display().to_string(),
        "version": version,
        "major": major,
        "version_output": text,
        "jarsigner": jarsigner.as_ref().map(|p| p.display().to_string()),
        "compatible": missing.is_empty(),
        "missing": missing,
    })
}

fn gradle_report() -> Value {
    let configured = env::var_os("HOPE_REAL_GRADLE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let gradle = configured
        .filter(|p| is_executable(p))
        .or_else(|| find_on_path("gradle"));
    let Some(gradle) = gradle else {
        return json!({
            "found": false, "path": null, "version": null, "compatible": false,
            "note": "project Gradle wrapper is used for builds; Gradle CLI is only needed to generate wrappers",
        });
    };
    let (ok, _path, text) = command_output(&gradle, &["--version"]);
    let text = text.unwrap_or_default();
    let version = text.lines().find(|line| line.starts_with("Gradle ")).map(|line| line.trim().to_string());
    json!({
        "found": ok,
        "path": gradle.display().to_string(),
        "version": version,
        "version_output": if ok { Some(text) } else { None },
        "compatible": ok,
        "compatible_range": "tested with Gradle 8.14; project wrapper remains authoritative",
    })
}

fn flutter_report(overrides: &ToolchainOverrides) -> Value {
    let flutter = overrides
        .flutter
        .clone()
        .or_else(|| env::var_os("HOPE_FLUTTER").filter(|v| !v.is_empty()).map(PathBuf::from))
        .or_else(|| find_on_path("flutter"));
    let Some(flutter) = flutter else {
        return json!({"found": false, "path": null, "version": null, "compatible": null, "note": "optional P1 adapter; Flutter SDK not found"});
    };
    let (ok, _path, text) = command_output(&flutter, &["--version"]);
    let text = text.unwrap_or_default();
    let version = first_line(&text);
    json!({
        "found": ok,
        "path": flutter.display().to_string(),
        "version": version,
        "compatible": ok,
        "note": if ok { "Flutter adapter available (release builds only)" } else { "flutter --version failed" },
    })
}

pub fn report(overrides: &ToolchainOverrides) -> Value {
    let sdk = sdk_report(overrides);
    let jdk = jdk_report(overrides);
    let gradle = gradle_report();
    let flutter = flutter_report(overrides);
    let mut missing = Vec::new();
    for key in ["missing"] {
        if let Some(items) = sdk.get(key).and_then(|v| v.as_array()) {
            for item in items {
                if let Some(text) = item.as_str() {
                    missing.push(format!("android_sdk: {text}"));
                }
            }
        }
        if let Some(items) = jdk.get(key).and_then(|v| v.as_array()) {
            for item in items {
                if let Some(text) = item.as_str() {
                    missing.push(format!("jdk: {text}"));
                }
            }
        }
    }
    let android_ready = sdk["compatible"].as_bool().unwrap_or(false)
        && jdk["compatible"].as_bool().unwrap_or(false);
    let gradle_ready = gradle["found"].as_bool().unwrap_or(false);
    json!({
        "compatible": android_ready,
        "android_build_ready": android_ready,
        "gradle_cli_available": gradle_ready,
        "flutter_available": flutter["found"].as_bool().unwrap_or(false),
        "android_sdk": sdk,
        "jdk": jdk,
        "gradle": gradle,
        "flutter": flutter,
        "missing": missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_java_major_versions() {
        assert_eq!(parse_java_major("openjdk version \"17.0.14\" 2025-01-21"), Some(17));
        assert_eq!(parse_java_major("java version \"1.8.0_401\""), Some(8));
        assert_eq!(parse_java_major("openjdk version \"21\" 2023-09-19"), Some(21));
        assert_eq!(parse_java_major("no version"), None);
    }

    #[test]
    fn report_has_documented_shape() {
        let report = report(&ToolchainOverrides::default());
        for key in ["android_sdk", "jdk", "gradle", "flutter", "compatible", "missing"] {
            assert!(report.get(key).is_some(), "missing report key {key}");
        }
        assert!(report["android_sdk"].is_object());
        assert!(report["jdk"].is_object());
    }
}
