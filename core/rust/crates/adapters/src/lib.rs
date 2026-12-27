//! Framework adapter contract (`docs/FRAMEWORK-ADAPTERS.md`).
//!
//! Implements the RN/Expo Gradle adapter and the P1 Flutter and Kotlin/Android
//! adapters:
//! detect (read-only) → validate → resolve toolchain → plan → snapshot/discover
//! artifacts. Detection and planning never mutate the workspace: no source
//! edits, no `npm install`, no Expo prebuild, no `flutter pub get`, no signing
//! changes. Execution is performed by the coordinator through the process
//! supervisor using the resolved plan program/args/cwd/env.

use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

pub const ADAPTER_ID: &str = "rn-expo";
pub const FLUTTER_ADAPTER_ID: &str = "flutter";
pub const KOTLIN_ADAPTER_ID: &str = "kotlin";
pub const ADAPTER_VERSION: &str = "1";
pub const DEFAULT_VARIANT: &str = "release";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    /// `HOPE_UNSUPPORTED_PROJECT`: not an RN/Expo project, missing android
    /// project/gradlew, ambiguous selection, or an invalid artifact/variant.
    UnsupportedProject(String),
    /// `HOPE_TOOLCHAIN_MISSING`: Android SDK / JDK / wrapper problem.
    ToolchainMissing(String),
    /// `HOPE_UNSUPPORTED_PROJECT`: unknown variant/flavor selection.
    UnsupportedVariant(String),
    /// `HOPE_BUILD_FAILED`: artifact discovery error.
    ArtifactDiscovery(String),
}

impl AdapterError {
    pub fn code(&self) -> &'static str {
        match self {
            AdapterError::UnsupportedProject(_) | AdapterError::UnsupportedVariant(_) => {
                "HOPE_UNSUPPORTED_PROJECT"
            }
            AdapterError::ToolchainMissing(_) => "HOPE_TOOLCHAIN_MISSING",
            AdapterError::ArtifactDiscovery(_) => "HOPE_BUILD_FAILED",
        }
    }
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdapterError::UnsupportedProject(m)
            | AdapterError::ToolchainMissing(m)
            | AdapterError::UnsupportedVariant(m)
            | AdapterError::ArtifactDiscovery(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for AdapterError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedProject {
    pub adapter: String,
    pub adapter_version: String,
    /// "expo", "react-native", "flutter", or "kotlin".
    pub framework: String,
    pub workspace: PathBuf,
    /// Gradle project root (`android/` for RN/Expo/Flutter, the workspace for
    /// Kotlin Android projects).
    pub android_dir: PathBuf,
    pub gradlew: PathBuf,
    pub package_name: Option<String>,
    pub application_id: Option<String>,
    pub flavors: Vec<String>,
    pub build_types: Vec<String>,
    pub abis: Vec<String>,
}

fn io_unsupported(context: &str, path: &Path, err: io::Error) -> AdapterError {
    AdapterError::UnsupportedProject(format!("{context} ({}, {err})", path.display()))
}

fn read_optional(path: &Path) -> Result<Option<String>, AdapterError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_unsupported("cannot read file", path, e)),
    }
}

fn is_executable_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_file() && (meta.permissions().mode() & 0o111 != 0)
        }
        Err(_) => false,
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn check_android_layout(workspace: &Path) -> Result<(PathBuf, PathBuf), AdapterError> {
    let android = workspace.join("android");
    match fs::symlink_metadata(&android) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(AdapterError::UnsupportedProject(
                    "android/ must be a real directory (symlink rejected)".to_string(),
                ));
            }
            if !meta.is_dir() {
                return Err(AdapterError::UnsupportedProject(
                    "android/ exists but is not a directory".to_string(),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(AdapterError::UnsupportedProject(
                "android/ directory not found: this project has no generated native Android project. Hope never runs Expo prebuild or installs dependencies; generate android/ yourself (e.g. `npx expo prebuild`) and retry".to_string(),
            ));
        }
        Err(e) => return Err(io_unsupported("cannot inspect android/", &android, e)),
    }
    let gradlew = android.join("gradlew");
    match fs::symlink_metadata(&gradlew) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(AdapterError::UnsupportedProject(
                    "android/gradlew must be a regular file (symlink rejected)".to_string(),
                ));
            }
            if !meta.file_type().is_file() {
                return Err(AdapterError::UnsupportedProject(
                    "android/gradlew is not a regular file".to_string(),
                ));
            }
            if meta.permissions().mode() & 0o111 == 0 {
                return Err(AdapterError::UnsupportedProject(
                    "android/gradlew is not executable; make the Gradle wrapper executable yourself (Hope does not chmod project files)".to_string(),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(AdapterError::UnsupportedProject(
                "android/gradlew not found: the Gradle wrapper is required and Hope never installs or generates it".to_string(),
            ));
        }
        Err(e) => return Err(io_unsupported("cannot inspect android/gradlew", &gradlew, e)),
    }
    Ok((android, gradlew))
}

fn framework_from_request(
    has_expo: bool,
    has_react_native: bool,
    requested: Option<&str>,
) -> Result<String, AdapterError> {
    let requested = requested.map(|v| v.trim().to_ascii_lowercase());
    let explicit = match requested.as_deref() {
        None | Some("") | Some("auto") | Some("rn-expo") => None,
        Some("expo") => Some("expo"),
        Some("react-native") => Some("react-native"),
        Some(other) => {
            return Err(AdapterError::UnsupportedProject(format!(
                "unsupported framework selection {other:?}; the RN/Expo adapter supports framework=expo or framework=react-native (or auto)"
            )))
        }
    };
    if !has_expo && !has_react_native {
        return Err(AdapterError::UnsupportedProject(
            "not a React Native or Expo project: package.json has no expo or react-native dependency".to_string(),
        ));
    }
    match explicit {
        Some("expo") if !has_expo => Err(AdapterError::UnsupportedProject(
            "framework=expo requested but package.json has no expo dependency".to_string(),
        )),
        Some("react-native") if !has_react_native => Err(AdapterError::UnsupportedProject(
            "framework=react-native requested but package.json has no react-native dependency"
                .to_string(),
        )),
        Some(label) => Ok(label.to_string()),
        None => Ok(if has_expo {
            "expo".to_string()
        } else {
            "react-native".to_string()
        }),
    }
}

/// Read-only detection of a React Native / Expo project with a generated
/// Android Gradle project.
pub fn detect_rn_expo(
    workspace: &Path,
    requested_framework: Option<&str>,
) -> Result<DetectedProject, AdapterError> {
    let workspace = fs::canonicalize(workspace).map_err(|e| {
        AdapterError::UnsupportedProject(format!(
            "workspace {} is not accessible: {e}",
            workspace.display()
        ))
    })?;
    let meta = fs::metadata(&workspace).map_err(|e| {
        AdapterError::UnsupportedProject(format!(
            "workspace {} metadata unavailable: {e}",
            workspace.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(AdapterError::UnsupportedProject(format!(
            "workspace {} is not a directory",
            workspace.display()
        )));
    }

    let package_path = workspace.join("package.json");
    let package_text = read_optional(&package_path)?.ok_or_else(|| {
        AdapterError::UnsupportedProject(format!(
            "package.json not found in {}; only React Native / Expo projects are supported",
            workspace.display()
        ))
    })?;
    let package: serde_json::Value = serde_json::from_str(&package_text).map_err(|e| {
        AdapterError::UnsupportedProject(format!(
            "package.json is not valid JSON ({}): {e}",
            package_path.display()
        ))
    })?;
    let deps = |section: &str| package.get(section).and_then(|v| v.as_object());
    let has_dep = |name: &str| {
        ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"]
            .iter()
            .any(|section| deps(section).map(|m| m.contains_key(name)).unwrap_or(false))
    };
    let framework = framework_from_request(has_dep("expo"), has_dep("react-native"), requested_framework)?;
    let package_name = package
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let (android_dir, gradlew) = check_android_layout(&workspace)?;

    let metadata = read_gradle_metadata(&android_dir)?;

    Ok(DetectedProject {
        adapter: ADAPTER_ID.to_string(),
        adapter_version: ADAPTER_VERSION.to_string(),
        framework,
        workspace,
        android_dir,
        gradlew,
        package_name,
        application_id: metadata.application_id,
        flavors: metadata.flavors,
        build_types: metadata.build_types,
        abis: metadata.abis,
    })
}

fn canonical_workspace(workspace: &Path) -> Result<PathBuf, AdapterError> {
    let workspace = fs::canonicalize(workspace).map_err(|e| {
        AdapterError::UnsupportedProject(format!(
            "workspace {} is not accessible: {e}",
            workspace.display()
        ))
    })?;
    let meta = fs::metadata(&workspace).map_err(|e| {
        AdapterError::UnsupportedProject(format!(
            "workspace {} metadata unavailable: {e}",
            workspace.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(AdapterError::UnsupportedProject(format!(
            "workspace {} is not a directory",
            workspace.display()
        )));
    }
    Ok(workspace)
}

/// Minimal read-only pubspec.yaml check for the Flutter SDK dependency or a
/// top-level `flutter:` section.
fn pubspec_has_flutter(text: &str) -> bool {
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed == "sdk: flutter" || trimmed.starts_with("sdk: flutter ") {
            return true;
        }
        if !line.starts_with(' ') && !line.starts_with('\t') {
            if trimmed == "flutter:" || trimmed.starts_with("flutter: ") {
                return true;
            }
        }
    }
    false
}

fn find_yaml_scalar(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some(rest) = line.strip_prefix(key) {
            let Some(value) = rest.trim_start().strip_prefix(':') else {
                continue;
            };
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn flutter_markers(workspace: &Path) -> bool {
    match fs::read_to_string(workspace.join("pubspec.yaml")) {
        Ok(text) => pubspec_has_flutter(&text),
        Err(_) => false,
    }
}

fn rn_project_markers(workspace: &Path) -> bool {
    let Ok(text) = fs::read_to_string(workspace.join("package.json")) else {
        return false;
    };
    let Ok(package) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"]
        .iter()
        .filter_map(|section| package.get(*section).and_then(|v| v.as_object()))
        .any(|deps| deps.contains_key("expo") || deps.contains_key("react-native"))
}

fn gradle_sources_text(workspace: &Path) -> String {
    let mut combined = String::new();
    for rel in [
        "build.gradle.kts",
        "build.gradle",
        "app/build.gradle.kts",
        "app/build.gradle",
    ] {
        if let Ok(text) = fs::read_to_string(workspace.join(rel)) {
            combined.push_str(&strip_gradle_comments(&text));
            combined.push('\n');
        }
    }
    combined
}

fn contains_kt_sources(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if contains_kt_sources(&path) {
                return true;
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("kt") {
            return true;
        }
    }
    false
}

fn has_android_application_plugin(cleaned: &str) -> bool {
    cleaned.contains("com.android.application")
        || cleaned.contains("android.application")
        || (cleaned.contains("applicationId") && cleaned.contains("android {"))
}

fn has_kotlin_android_plugin(cleaned: &str, workspace: &Path) -> bool {
    cleaned.contains("org.jetbrains.kotlin.android")
        || cleaned.contains("kotlin-android")
        || cleaned.contains("kotlin.android")
        || cleaned.contains("kotlin(\"android\")")
        || cleaned.contains("kotlin('android')")
        || contains_kt_sources(&workspace.join("app/src"))
}

fn kotlin_project_markers(workspace: &Path) -> bool {
    let root_gradlew = workspace.join("gradlew");
    let has_settings = workspace.join("settings.gradle.kts").is_file()
        || workspace.join("settings.gradle").is_file();
    let has_app_gradle = workspace.join("app/build.gradle.kts").is_file()
        || workspace.join("app/build.gradle").is_file();
    if !is_executable_file(&root_gradlew) || !has_settings || !has_app_gradle {
        return false;
    }
    let cleaned = gradle_sources_text(workspace);
    has_android_application_plugin(&cleaned) && has_kotlin_android_plugin(&cleaned, workspace)
}

/// Dispatches read-only project detection. `requested_framework` may be
/// `auto`/absent for marker detection, or one of `expo`, `react-native`,
/// `rn-expo`, `flutter`, `kotlin` (`kotlin-android`).
pub fn detect_project(
    workspace: &Path,
    requested_framework: Option<&str>,
) -> Result<DetectedProject, AdapterError> {
    let requested = requested_framework
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty());
    let explicit = match requested.as_deref() {
        None | Some("auto") => None,
        Some("expo") | Some("react-native") | Some("rn-expo") | Some("rn") => Some("rn-expo"),
        Some("flutter") => Some("flutter"),
        Some("kotlin") | Some("kotlin-android") => Some("kotlin"),
        Some(other) => {
            return Err(AdapterError::UnsupportedProject(format!(
                "unsupported framework selection {other:?}; supported frameworks: react-native, expo, flutter, kotlin (or auto)"
            )))
        }
    };

    match explicit {
        Some("rn-expo") => {
            let rn_request = match requested.as_deref() {
                Some("expo") => Some("expo"),
                Some("react-native") => Some("react-native"),
                _ => None,
            };
            detect_rn_expo(workspace, rn_request)
        }
        Some("flutter") => detect_flutter(workspace),
        Some("kotlin") => detect_kotlin(workspace),
        Some(_) => unreachable!("framework was normalized above"),
        None => {
            let flutter = flutter_markers(workspace);
            let rn = rn_project_markers(workspace);
            let kotlin = kotlin_project_markers(workspace);
            let mut found = Vec::new();
            if flutter {
                found.push("flutter");
            }
            if rn {
                found.push("react-native/expo");
            }
            if kotlin {
                found.push("kotlin");
            }
            if found.len() > 1 {
                return Err(AdapterError::UnsupportedProject(format!(
                    "ambiguous project: markers for [{}]; pass framework=<name> explicitly",
                    found.join(", ")
                )));
            }
            if flutter {
                return detect_flutter(workspace);
            }
            if rn {
                return detect_rn_expo(workspace, None);
            }
            if kotlin {
                return detect_kotlin(workspace);
            }
            if workspace.join("package.json").is_file() {
                return detect_rn_expo(workspace, None);
            }
            if workspace.join("pubspec.yaml").is_file() {
                return detect_flutter(workspace);
            }
            if workspace.join("gradlew").is_file() {
                return detect_kotlin(workspace);
            }
            Err(AdapterError::UnsupportedProject(format!(
                "unsupported project in {}: expected a React Native/Expo package.json, a Flutter pubspec.yaml, or a Kotlin Android Gradle project (root gradlew + settings.gradle(.kts) + app/build.gradle(.kts))",
                workspace.display()
            )))
        }
    }
}

/// Read-only detection of a Flutter project with a generated Android project.
pub fn detect_flutter(workspace: &Path) -> Result<DetectedProject, AdapterError> {
    let workspace = canonical_workspace(workspace)?;
    let pubspec_path = workspace.join("pubspec.yaml");
    let pubspec = read_optional(&pubspec_path)?.ok_or_else(|| {
        AdapterError::UnsupportedProject(format!(
            "pubspec.yaml not found in {}; only Flutter projects are supported by the Flutter adapter",
            workspace.display()
        ))
    })?;
    if !pubspec_has_flutter(&pubspec) {
        return Err(AdapterError::UnsupportedProject(format!(
            "not a Flutter project: {} must declare the flutter SDK dependency",
            pubspec_path.display()
        )));
    }
    let package_name = find_yaml_scalar(&pubspec, "name");
    let (android_dir, gradlew) = check_android_layout(&workspace)?;
    let metadata = read_gradle_metadata(&android_dir)?;
    Ok(DetectedProject {
        adapter: FLUTTER_ADAPTER_ID.to_string(),
        adapter_version: ADAPTER_VERSION.to_string(),
        framework: "flutter".to_string(),
        workspace,
        android_dir,
        gradlew,
        package_name,
        application_id: metadata.application_id,
        flavors: metadata.flavors,
        build_types: metadata.build_types,
        abis: metadata.abis,
    })
}

fn check_root_gradlew(workspace: &Path) -> Result<PathBuf, AdapterError> {
    let gradlew = workspace.join("gradlew");
    match fs::symlink_metadata(&gradlew) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(AdapterError::UnsupportedProject(
                    "gradlew must be a regular file (symlink rejected)".to_string(),
                ));
            }
            if !meta.is_file() {
                return Err(AdapterError::UnsupportedProject(
                    "gradlew is not a regular file".to_string(),
                ));
            }
            if meta.permissions().mode() & 0o111 == 0 {
                return Err(AdapterError::UnsupportedProject(
                    "gradlew is not executable; make the Gradle wrapper executable yourself (Hope does not chmod project files)".to_string(),
                ));
            }
            Ok(gradlew)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(AdapterError::UnsupportedProject(
            "gradlew not found at the project root: the Gradle wrapper is required for Kotlin Android projects and Hope never installs or generates it".to_string(),
        )),
        Err(e) => Err(io_unsupported("cannot inspect gradlew", &gradlew, e)),
    }
}

/// Read-only detection of a Kotlin Android Gradle project with the Gradle
/// wrapper at the workspace root.
pub fn detect_kotlin(workspace: &Path) -> Result<DetectedProject, AdapterError> {
    let workspace = canonical_workspace(workspace)?;
    let gradlew = check_root_gradlew(&workspace)?;
    let settings_path = if workspace.join("settings.gradle.kts").is_file() {
        workspace.join("settings.gradle.kts")
    } else if workspace.join("settings.gradle").is_file() {
        workspace.join("settings.gradle")
    } else {
        return Err(AdapterError::UnsupportedProject(format!(
            "settings.gradle or settings.gradle.kts not found in {}; not a Gradle Android project",
            workspace.display()
        )));
    };
    let app_gradle_path = if workspace.join("app/build.gradle.kts").is_file() {
        workspace.join("app/build.gradle.kts")
    } else if workspace.join("app/build.gradle").is_file() {
        workspace.join("app/build.gradle")
    } else {
        return Err(AdapterError::UnsupportedProject(format!(
            "app/build.gradle or app/build.gradle.kts not found in {}; only single-app Kotlin Android Gradle projects are supported",
            workspace.display()
        )));
    };
    let app_gradle = fs::read_to_string(&app_gradle_path)
        .map_err(|e| io_unsupported("cannot read file", &app_gradle_path, e))?;
    let cleaned = gradle_sources_text(&workspace);
    if !has_android_application_plugin(&cleaned) {
        return Err(AdapterError::UnsupportedProject(
            "not an Android application Gradle project: app/build.gradle(.kts) must apply com.android.application"
                .to_string(),
        ));
    }
    if !has_kotlin_android_plugin(&strip_gradle_comments(&app_gradle), &workspace)
        && !has_kotlin_android_plugin(&cleaned, &workspace)
    {
        return Err(AdapterError::UnsupportedProject(
            "not a Kotlin Android project: apply the Kotlin Android plugin (org.jetbrains.kotlin.android / kotlin-android) or add Kotlin sources"
                .to_string(),
        ));
    }
    let settings_text = fs::read_to_string(&settings_path)
        .map_err(|e| io_unsupported("cannot read file", &settings_path, e))?;
    let package_name = find_assignment_quoted(&strip_gradle_comments(&settings_text), "rootProject.name");
    let metadata = read_gradle_metadata(&workspace)?;
    Ok(DetectedProject {
        adapter: KOTLIN_ADAPTER_ID.to_string(),
        adapter_version: ADAPTER_VERSION.to_string(),
        framework: "kotlin".to_string(),
        android_dir: workspace.clone(),
        workspace,
        gradlew,
        package_name,
        application_id: metadata.application_id,
        flavors: metadata.flavors,
        build_types: metadata.build_types,
        abis: metadata.abis,
    })
}

// ---- minimal read-only Gradle text parsing ----

fn strip_gradle_comments(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut string_quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = string_quote {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == q {
                string_quote = None;
            }
            i += 1;
            continue;
        }
        if c == '"' || c == '\'' {
            string_quote = Some(c);
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

struct GradleMetadata {
    application_id: Option<String>,
    flavors: Vec<String>,
    build_types: Vec<String>,
    abis: Vec<String>,
}

fn read_gradle_metadata(android_dir: &Path) -> Result<GradleMetadata, AdapterError> {
    let gradle_text = match read_optional(&android_dir.join("app/build.gradle.kts"))? {
        Some(text) => Some(text),
        None => read_optional(&android_dir.join("app/build.gradle"))?,
    };
    let cleaned = gradle_text
        .as_deref()
        .map(strip_gradle_comments)
        .unwrap_or_default();
    let application_id = find_assignment_quoted(&cleaned, "applicationId");
    let flavors = extract_block_identifiers(&cleaned, "productFlavors");
    let mut build_types = extract_block_identifiers(&cleaned, "buildTypes");
    for default_type in ["release", "debug"] {
        if !build_types.iter().any(|t| t == default_type) {
            build_types.push(default_type.to_string());
        }
    }
    let abis = extract_quoted_list_after(&cleaned, "abiFilters");
    Ok(GradleMetadata {
        application_id,
        flavors,
        build_types,
        abis,
    })
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn find_token(chars: &[char], keyword: &str, from: usize) -> Option<usize> {
    let kw: Vec<char> = keyword.chars().collect();
    if kw.is_empty() || from >= chars.len() {
        return None;
    }
    let mut i = from;
    while i + kw.len() <= chars.len() {
        if chars[i..i + kw.len()] == kw[..] {
            let before_ok = i == 0 || !is_ident_char(chars[i - 1]);
            let after_ok = i + kw.len() == chars.len() || !is_ident_char(chars[i + kw.len()]);
            if before_ok && after_ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Returns the body inside the first `keyword { ... }` block.
fn find_block_body(chars: &[char], keyword: &str) -> Option<String> {
    let mut search_from = 0usize;
    loop {
        let pos = find_token(chars, keyword, search_from)?;
        let mut i = pos + keyword.chars().count();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '{' {
            search_from = pos + keyword.chars().count();
            continue;
        }
        let start = i + 1;
        let mut depth = 1usize;
        i += 1;
        let mut quote: Option<char> = None;
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = quote {
                if c == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match c {
                '"' | '\'' => quote = Some(c),
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(chars[start..i].iter().collect());
                    }
                }
                _ => {}
            }
            i += 1;
        }
        return Some(chars[start..].iter().collect());
    }
}

/// Names of blocks declared directly inside `keyword { ... }` (e.g. product
/// flavor names inside `productFlavors { free { ... } }`).
fn extract_block_identifiers(text: &str, keyword: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let Some(body) = find_block_body(&chars, keyword) else {
        return Vec::new();
    };
    let body_chars: Vec<char> = body.chars().collect();
    let mut names = Vec::new();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    while i < body_chars.len() {
        let c = body_chars[i];
        if let Some(q) = quote {
            if c == '\\' && i + 1 < body_chars.len() {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == '"' || c == '\'' {
            quote = Some(c);
            i += 1;
            continue;
        }
        if depth == 0 {
            if c.is_ascii_alphabetic() || c == '_' {
                let start = i;
                while i < body_chars.len() && is_ident_char(body_chars[i]) {
                    i += 1;
                }
                let ident: String = body_chars[start..i].iter().collect();
                let mut j = i;
                while j < body_chars.len() && body_chars[j].is_whitespace() {
                    j += 1;
                }
                // Kotlin DSL declares flavors/build types as `create("free") { ... }`
                // or `getByName("free") { ... }`; accept the first quoted argument.
                let mut quoted_name: Option<String> = None;
                if j < body_chars.len() && body_chars[j] == '(' {
                    let mut k = j + 1;
                    let mut paren_depth = 1usize;
                    let mut inner_quote: Option<char> = None;
                    while k < body_chars.len() && paren_depth > 0 {
                        let ch = body_chars[k];
                        if let Some(q) = inner_quote {
                            if ch == q {
                                inner_quote = None;
                            }
                        } else {
                            match ch {
                                '"' | '\'' => {
                                    inner_quote = Some(ch);
                                    let q = ch;
                                    k += 1;
                                    let value_start = k;
                                    while k < body_chars.len() && body_chars[k] != q {
                                        k += 1;
                                    }
                                    if k < body_chars.len() && quoted_name.is_none() {
                                        let value: String = body_chars[value_start..k].iter().collect();
                                        if !value.is_empty() {
                                            quoted_name = Some(value);
                                        }
                                    }
                                    continue;
                                }
                                '(' => paren_depth += 1,
                                ')' => paren_depth -= 1,
                                _ => {}
                            }
                        }
                        k += 1;
                    }
                    if paren_depth == 0 {
                        j = k;
                        while j < body_chars.len() && body_chars[j].is_whitespace() {
                            j += 1;
                        }
                    }
                }
                if j < body_chars.len() && body_chars[j] == '{' {
                    let name = quoted_name.take().unwrap_or(ident);
                    if !names.contains(&name) {
                        names.push(name);
                    }
                    // Descend into the block so nested `release { ... }` is not
                    // treated as a sibling declaration.
                    depth = 1;
                    i = j + 1;
                    continue;
                }
                continue;
            }
            if c == '{' {
                depth += 1;
            }
        } else {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
        }
        i += 1;
    }
    names
}

/// Finds `keyword "value"` or `keyword = "value"` and returns the first quoted value.
fn find_assignment_quoted(text: &str, keyword: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let pos = find_token(&chars, keyword, 0)?;
    let mut i = pos + keyword.chars().count();
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i < chars.len() && chars[i] == '=' {
        i += 1;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
    }
    if i >= chars.len() || (chars[i] != '"' && chars[i] != '\'') {
        return None;
    }
    let quote = chars[i];
    i += 1;
    let start = i;
    while i < chars.len() && chars[i] != quote {
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    Some(chars[start..i].iter().collect())
}

fn extract_quoted_list_after(text: &str, keyword: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let Some(pos) = find_token(&chars, keyword, 0) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    let mut i = pos + keyword.chars().count();
    let mut paren_depth = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' {
            let quote = c;
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != quote {
                i += 1;
            }
            if i < chars.len() {
                let value: String = chars[start..i].iter().collect();
                if !value.is_empty() && !values.contains(&value) {
                    values.push(value);
                }
            }
            i += 1;
            continue;
        }
        match c {
            '(' => paren_depth += 1,
            ')' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
                if paren_depth == 0 {
                    break;
                }
            }
            '}' => break,
            _ => {}
        }
        i += 1;
    }
    values
}

// ---- toolchain resolution ----

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolchainOverrides {
    pub android_sdk: Option<PathBuf>,
    pub jdk_home: Option<PathBuf>,
    pub apksigner: Option<PathBuf>,
    pub jarsigner: Option<PathBuf>,
    /// Flutter SDK executable override (default: $HOPE_FLUTTER or `flutter` on PATH).
    pub flutter: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedToolchain {
    pub android_sdk: PathBuf,
    /// JDK home when known (explicit `--jdk-home`, `JAVA_HOME`, or inferred from a PATH java).
    pub java_home: Option<PathBuf>,
    /// Resolved `java` executable (when known).
    pub java: Option<PathBuf>,
    pub gradlew: PathBuf,
    pub apksigner: Option<PathBuf>,
    pub jarsigner: Option<PathBuf>,
    /// Resolved Flutter SDK executable when explicitly configured or on PATH.
    pub flutter: Option<PathBuf>,
}

fn validate_sdk_dir(sdk: &Path, origin: &str) -> Result<PathBuf, AdapterError> {
    match fs::symlink_metadata(sdk) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(AdapterError::ToolchainMissing(format!(
                "{origin}: Android SDK path {} is not a directory",
                sdk.display()
            )))
        }
        Err(_) => {
            return Err(AdapterError::ToolchainMissing(format!(
                "{origin}: Android SDK path {} does not exist",
                sdk.display()
            )))
        }
    }
    let canonical = fs::canonicalize(sdk).map_err(|e| {
        AdapterError::ToolchainMissing(format!(
            "{origin}: cannot resolve Android SDK {}: {e}",
            sdk.display()
        ))
    })?;
    let platforms = canonical.join("platforms");
    let has_platform = fs::read_dir(&platforms)
        .ok()
        .map(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .join("android.jar")
                    .is_file()
            })
        })
        .unwrap_or(false);
    if !has_platform {
        return Err(AdapterError::ToolchainMissing(format!(
            "Android SDK at {} has no platforms/android-*/android.jar; install SDK platforms yourself (Hope never auto-installs toolchains)",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn sdk_from_local_properties(workspace: &Path) -> Option<(PathBuf, String)> {
    let text = fs::read_to_string(workspace.join("local.properties")).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("sdk.dir=") {
            let value = rest.trim();
            if !value.is_empty() {
                return Some((PathBuf::from(value), "local.properties sdk.dir".to_string()));
            }
        }
    }
    None
}

fn resolve_sdk(workspace: &Path, overrides: &ToolchainOverrides) -> Result<PathBuf, AdapterError> {
    if let Some(sdk) = &overrides.android_sdk {
        return validate_sdk_dir(sdk, "--android-sdk");
    }
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(value) = std::env::var_os(var) {
            if !value.is_empty() {
                return validate_sdk_dir(Path::new(&value), var);
            }
        }
    }
    if let Some((path, origin)) = sdk_from_local_properties(workspace) {
        return validate_sdk_dir(&path, &origin);
    }
    Err(AdapterError::ToolchainMissing(
        "Android SDK not found: pass --android-sdk, set ANDROID_HOME/ANDROID_SDK_ROOT, or set sdk.dir in local.properties (Hope never installs the SDK)".to_string(),
    ))
}

fn resolve_jdk(overrides: &ToolchainOverrides) -> Result<(Option<PathBuf>, Option<PathBuf>), AdapterError> {
    if let Some(home) = &overrides.jdk_home {
        let java = home.join("bin").join("java");
        if !is_executable_file(&java) {
            return Err(AdapterError::ToolchainMissing(format!(
                "--jdk-home {} does not contain an executable bin/java",
                home.display()
            )));
        }
        let home = fs::canonicalize(home).unwrap_or_else(|_| home.clone());
        return Ok((Some(home), Some(java)));
    }
    if let Some(value) = std::env::var_os("JAVA_HOME") {
        if !value.is_empty() {
            let home = PathBuf::from(value);
            let java = home.join("bin").join("java");
            if !is_executable_file(&java) {
                return Err(AdapterError::ToolchainMissing(format!(
                    "JAVA_HOME {} does not contain an executable bin/java",
                    home.display()
                )));
            }
            return Ok((Some(home), Some(java)));
        }
    }
    if let Some(java) = find_on_path("java") {
        let inferred_home = java
            .parent()
            .and_then(|bin| bin.parent())
            .filter(|_| java.parent().map(|b| b.ends_with("bin")).unwrap_or(false))
            .map(|home| home.to_path_buf());
        return Ok((inferred_home, Some(java)));
    }
    Err(AdapterError::ToolchainMissing(
        "Java runtime not found: pass --jdk-home, set JAVA_HOME, or put java on PATH (Hope never installs a JDK)".to_string(),
    ))
}

fn find_apksigner_in_sdk(sdk: &Path) -> Option<PathBuf> {
    let build_tools = sdk.join("build-tools");
    let entries = fs::read_dir(&build_tools).ok()?;
    let mut candidates: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let bin = entry.path().join("apksigner");
        if !is_executable_file(&bin) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let key: Vec<u64> = name
            .split(|c: char| !c.is_ascii_digit())
            .filter(|part| !part.is_empty())
            .filter_map(|part| part.parse::<u64>().ok())
            .collect();
        candidates.push((key, bin));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.pop().map(|(_, path)| path)
}

pub fn resolve_toolchain(
    workspace: &Path,
    overrides: &ToolchainOverrides,
) -> Result<ResolvedToolchain, AdapterError> {
    let workspace = fs::canonicalize(workspace).map_err(|e| {
        AdapterError::UnsupportedProject(format!(
            "workspace {} is not accessible: {e}",
            workspace.display()
        ))
    })?;
    let android_dir = workspace.join("android");
    let gradlew = if fs::symlink_metadata(&android_dir).is_ok() {
        check_android_layout(&workspace)?.1
    } else {
        check_root_gradlew(&workspace)?
    };
    let android_sdk = resolve_sdk(&workspace, overrides)?;
    let (java_home, java) = resolve_jdk(overrides)?;

    let apksigner = if let Some(explicit) = &overrides.apksigner {
        if !is_executable_file(explicit) {
            return Err(AdapterError::ToolchainMissing(format!(
                "--apksigner {} is not an executable file",
                explicit.display()
            )));
        }
        Some(explicit.clone())
    } else if let Some(env_path) = std::env::var_os("HOPE_APKSIGNER").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(env_path);
        if !is_executable_file(&path) {
            return Err(AdapterError::ToolchainMissing(format!(
                "HOPE_APKSIGNER points to {} which is not an executable file",
                path.display()
            )));
        }
        Some(path)
    } else {
        find_apksigner_in_sdk(&android_sdk)
    };

    let jarsigner = if let Some(explicit) = &overrides.jarsigner {
        if !is_executable_file(explicit) {
            return Err(AdapterError::ToolchainMissing(format!(
                "--jarsigner {} is not an executable file",
                explicit.display()
            )));
        }
        Some(explicit.clone())
    } else if let Some(env_path) = std::env::var_os("HOPE_JARSIGNER").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(env_path);
        if !is_executable_file(&path) {
            return Err(AdapterError::ToolchainMissing(format!(
                "HOPE_JARSIGNER points to {} which is not an executable file",
                path.display()
            )));
        }
        Some(path)
    } else if let Some(home) = &java_home {
        let candidate = home.join("bin").join("jarsigner");
        if is_executable_file(&candidate) {
            Some(candidate)
        } else {
            find_on_path("jarsigner")
        }
    } else {
        find_on_path("jarsigner")
    };

    let flutter = if let Some(explicit) = &overrides.flutter {
        if !is_executable_file(explicit) {
            return Err(AdapterError::ToolchainMissing(format!(
                "--flutter {} is not an executable file",
                explicit.display()
            )));
        }
        Some(explicit.clone())
    } else if let Some(env_path) = std::env::var_os("HOPE_FLUTTER").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(env_path);
        if !is_executable_file(&path) {
            return Err(AdapterError::ToolchainMissing(format!(
                "HOPE_FLUTTER points to {} which is not an executable file",
                path.display()
            )));
        }
        Some(path)
    } else {
        find_on_path("flutter")
    };

    Ok(ResolvedToolchain {
        android_sdk,
        java_home,
        java,
        gradlew,
        apksigner,
        jarsigner,
        flutter,
    })
}

// ---- build planning ----

/// Effective Gradle launch policy applied without mutating project files.
/// `tuned` matches the H13 optimized-Gradle parity profile: parallel task
/// execution with bounded workers, Gradle build-cache, and launcher JVM options.
/// Gradle's build daemon may use different JVM arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GradleTuning {
    pub enabled: bool,
    pub parallel: bool,
    pub build_cache: bool,
    pub max_workers: u32,
    pub jvm_xmx_mib: u64,
}

impl Default for GradleTuning {
    fn default() -> Self {
        GradleTuning {
            enabled: true,
            parallel: true,
            build_cache: true,
            max_workers: 2,
            jvm_xmx_mib: 768,
        }
    }
}

impl GradleTuning {
    pub fn key(&self) -> String {
        if !self.enabled {
            "off".to_string()
        } else {
            format!(
                "tuned:p{}:bc{}:w{}:xmx{}",
                u8::from(self.parallel),
                u8::from(self.build_cache),
                self.max_workers,
                self.jvm_xmx_mib
            )
        }
    }

    pub fn validate(&self) -> Result<(), AdapterError> {
        if self.max_workers == 0 || self.max_workers > 64 {
            return Err(AdapterError::UnsupportedVariant(
                "gradle max-workers must be 1..=64".to_string(),
            ));
        }
        if self.jvm_xmx_mib < 256 || self.jvm_xmx_mib > 8192 {
            return Err(AdapterError::UnsupportedVariant(
                "gradle jvm-xmx-mb must be 256..=8192".to_string(),
            ));
        }
        Ok(())
    }
}

/// Applies the tuned invocation policy to a Gradle-backed plan (RN/Expo or
/// Kotlin Android). Flutter plans and non-enabled policies are untouched.
/// Returns true when launch flags were applied.
pub fn apply_gradle_tuning(plan: &mut BuildPlan, tuning: &GradleTuning) -> bool {
    if !tuning.enabled || !matches!(plan.adapter.as_str(), "rn-expo" | "kotlin") {
        return false;
    }
    if let Some(existing) = &plan.gradle_tuning {
        return existing == tuning;
    }
    if tuning.build_cache && !plan.args.iter().any(|a| a == "--build-cache" || a == "--no-build-cache") {
        plan.args.push("--build-cache".to_string());
    }
    if tuning.parallel && !plan.args.iter().any(|a| a == "--parallel" || a == "--no-parallel") {
        plan.args.push("--parallel".to_string());
    }
    if !plan.args.iter().any(|a| a.starts_with("--max-workers")) {
        plan.args.push(format!("--max-workers={}", tuning.max_workers));
    }
    // Launcher JVM options match the optimized-Gradle baseline without
    // modifying project files; daemon and worker heaps may differ.
    plan.gradle_tuning = Some(tuning.clone());
    plan.fingerprint = format!("{}:gradle:{}", plan.fingerprint, tuning.key());
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanRequest {
    /// "apk" or "aab".
    pub artifact: String,
    /// Build type; defaults to "release".
    pub variant: Option<String>,
    /// Required when the project declares product flavors.
    pub flavor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildPlan {
    pub adapter: String,
    pub adapter_version: String,
    pub framework: String,
    pub workspace: PathBuf,
    pub android_dir: PathBuf,
    /// Executable to spawn (the project's Gradle wrapper; never a shell).
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub task: String,
    pub artifact: String,
    pub variant: String,
    pub flavor: Option<String>,
    pub application_id: Option<String>,
    pub toolchain: ResolvedToolchain,
    /// Stable profile/cache fingerprint for this build shape.
    pub fingerprint: String,
    pub output_dir: PathBuf,
    pub expected_extension: String,
    pub abis: Vec<String>,
    /// Effective Gradle tuning attached by `apply_gradle_tuning`; the
    /// fingerprint also carries the tuning key for cache/profile invalidation.
    #[serde(default)]
    pub gradle_tuning: Option<GradleTuning>,
}

impl BuildPlan {
    /// Environment additions for the Gradle child process. Inherited env is
    /// otherwise left untouched (no environment dump is logged).
    pub fn environment(&self) -> Vec<(String, String)> {
        let mut env = vec![
            (
                "ANDROID_HOME".to_string(),
                self.toolchain.android_sdk.display().to_string(),
            ),
            (
                "ANDROID_SDK_ROOT".to_string(),
                self.toolchain.android_sdk.display().to_string(),
            ),
        ];
        if let Some(java_home) = &self.toolchain.java_home {
            env.push(("JAVA_HOME".to_string(), java_home.display().to_string()));
        }
        if let Some(tuning) = &self.gradle_tuning {
            if tuning.enabled {
                env.push((
                    "GRADLE_OPTS".to_string(),
                    format!(
                        "-Xmx{}m -Dorg.gradle.workers.max={}",
                        tuning.jvm_xmx_mib, tuning.max_workers
                    ),
                ));
            }
        }
        env
    }

    /// Resource-profile identity shared across applications/build copies for
    /// the same framework/task/output shape and tuning policy. Unlike
    /// `fingerprint`, it intentionally excludes application_id and flavor so
    /// learned demand applies to the next project.
    pub fn resource_profile_key(&self) -> String {
        let tuning = self
            .gradle_tuning
            .as_ref()
            .map(GradleTuning::key)
            .unwrap_or_else(|| "off".to_string());
        format!(
            "profile:{}:{}:{}:{}:{}:{}",
            self.adapter,
            self.adapter_version,
            self.framework,
            self.task,
            self.artifact,
            tuning
        )
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => {
            let mut out = String::new();
            out.extend(first.to_uppercase());
            out.push_str(&chars.as_str().to_ascii_lowercase());
            out
        }
        None => String::new(),
    }
}

fn resolve_choice<'a>(
    value: &str,
    choices: &'a [String],
    what: &str,
) -> Result<String, AdapterError> {
    if let Some(found) = choices
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(value))
    {
        Ok(found.clone())
    } else if choices.is_empty() {
        Err(AdapterError::UnsupportedVariant(format!(
            "unsupported {what} {value:?}: project defines none"
        )))
    } else {
        Err(AdapterError::UnsupportedVariant(format!(
            "unsupported {what} {value:?}; available: [{}]",
            choices.join(", ")
        )))
    }
}

fn resolve_flavor(
    project: &DetectedProject,
    request: &PlanRequest,
) -> Result<Option<String>, AdapterError> {
    match request.flavor.as_deref().map(|f| f.trim()) {
        Some(f) if !f.is_empty() => {
            if project.flavors.is_empty() {
                return Err(AdapterError::UnsupportedVariant(format!(
                    "unsupported flavor {f:?}: project defines no product flavors"
                )));
            }
            Ok(Some(resolve_choice(f, &project.flavors, "flavor")?))
        }
        _ => {
            if !project.flavors.is_empty() {
                return Err(AdapterError::UnsupportedVariant(format!(
                    "project defines product flavors [{}]; select one with the flavor parameter",
                    project.flavors.join(", ")
                )));
            }
            Ok(None)
        }
    }
}

/// Plans the wrapper command for an RN/Expo, Kotlin Android, or Flutter
/// project. Read-only: no project files are created or modified.
pub fn plan_build(
    project: &DetectedProject,
    request: &PlanRequest,
    toolchain: &ResolvedToolchain,
) -> Result<BuildPlan, AdapterError> {
    match project.adapter.as_str() {
        FLUTTER_ADAPTER_ID => plan_flutter_build(project, request, toolchain),
        KOTLIN_ADAPTER_ID | ADAPTER_ID => plan_gradle_build(project, request, toolchain),
        other => Err(AdapterError::UnsupportedProject(format!(
            "unsupported adapter {other:?}; supported adapters: rn-expo, flutter, kotlin"
        ))),
    }
}

fn plan_gradle_build(
    project: &DetectedProject,
    request: &PlanRequest,
    toolchain: &ResolvedToolchain,
) -> Result<BuildPlan, AdapterError> {
    let artifact = request.artifact.trim().to_ascii_lowercase();
    let prefix = match artifact.as_str() {
        "apk" => "assemble",
        "aab" => "bundle",
        other => {
            return Err(AdapterError::UnsupportedVariant(format!(
                "unsupported artifact type {other:?}; expected apk or aab"
            )))
        }
    };
    let variant = match request.variant.as_deref().map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if !v.is_empty() => v,
        _ => DEFAULT_VARIANT.to_string(),
    };
    let variant = resolve_choice(&variant, &project.build_types, "variant")?;
    let flavor = resolve_flavor(project, request)?;

    let mut task = String::from(prefix);
    if let Some(f) = &flavor {
        task.push_str(&capitalize(f));
    }
    task.push_str(&capitalize(&variant));

    let args = vec![
        task.clone(),
        "--console=plain".to_string(),
        "--no-daemon".to_string(),
    ];

    // Gradle output directories are `apk/` for APKs and `bundle/` for AABs.
    let output_kind = match artifact.as_str() {
        "apk" => "apk",
        "aab" => "bundle",
        _ => unreachable!("artifact validated above"),
    };
    let mut output_dir = project
        .android_dir
        .join("app")
        .join("build")
        .join("outputs")
        .join(output_kind);
    if let Some(f) = &flavor {
        output_dir.push(f);
    }
    output_dir.push(&variant);

    let identity = project
        .application_id
        .clone()
        .or_else(|| project.package_name.clone())
        .unwrap_or_else(|| "unknown".to_string());
    let fingerprint = format!(
        "{}:{}:{}:{}:{}:{}:{}",
        project.adapter,
        ADAPTER_VERSION,
        project.framework,
        identity,
        variant,
        flavor.as_deref().unwrap_or("-"),
        artifact
    );

    Ok(BuildPlan {
        adapter: project.adapter.clone(),
        adapter_version: project.adapter_version.clone(),
        framework: project.framework.clone(),
        workspace: project.workspace.clone(),
        android_dir: project.android_dir.clone(),
        program: toolchain.gradlew.clone(),
        args,
        cwd: project.android_dir.clone(),
        task,
        artifact: artifact.clone(),
        variant,
        flavor,
        application_id: project.application_id.clone(),
        toolchain: toolchain.clone(),
        fingerprint,
        output_dir,
        expected_extension: artifact,
        abis: project.abis.clone(),
        gradle_tuning: None,
    })
}

fn plan_flutter_build(
    project: &DetectedProject,
    request: &PlanRequest,
    toolchain: &ResolvedToolchain,
) -> Result<BuildPlan, AdapterError> {
    let artifact = request.artifact.trim().to_ascii_lowercase();
    let subcommand = match artifact.as_str() {
        "apk" => "apk",
        "aab" => "appbundle",
        other => {
            return Err(AdapterError::UnsupportedVariant(format!(
                "unsupported artifact type {other:?}; expected apk or aab"
            )))
        }
    };
    let variant = match request.variant.as_deref().map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if !v.is_empty() && v != DEFAULT_VARIANT => {
            return Err(AdapterError::UnsupportedVariant(format!(
                "unsupported variant {v:?}: Flutter builds app bundles with --release in this adapter"
            )))
        }
        _ => DEFAULT_VARIANT.to_string(),
    };
    let flavor = resolve_flavor(project, request)?;
    let flutter = toolchain.flutter.clone().ok_or_else(|| {
        AdapterError::ToolchainMissing(
            "Flutter SDK executable not found: pass --flutter, set HOPE_FLUTTER, or put flutter on PATH (Hope never installs the Flutter SDK)".to_string(),
        )
    })?;

    let mut args = vec![
        "build".to_string(),
        subcommand.to_string(),
        "--release".to_string(),
        "--no-pub".to_string(),
    ];
    if let Some(f) = &flavor {
        args.push("--flavor".to_string());
        args.push(f.clone());
    }
    let task = match &flavor {
        Some(f) => format!("flutter build {subcommand} --release --no-pub --flavor {f}"),
        None => format!("flutter build {subcommand} --release --no-pub"),
    };

    let output_dir = match artifact.as_str() {
        "apk" => project.workspace.join("build/app/outputs/flutter-apk"),
        "aab" => project.workspace.join("build/app/outputs/bundle"),
        _ => unreachable!("artifact validated above"),
    };
    let identity = project
        .application_id
        .clone()
        .or_else(|| project.package_name.clone())
        .unwrap_or_else(|| "unknown".to_string());
    let fingerprint = format!(
        "{}:{}:{}:{}:{}:{}:{}",
        FLUTTER_ADAPTER_ID,
        ADAPTER_VERSION,
        project.framework,
        identity,
        variant,
        flavor.as_deref().unwrap_or("-"),
        artifact
    );

    Ok(BuildPlan {
        adapter: project.adapter.clone(),
        adapter_version: project.adapter_version.clone(),
        framework: project.framework.clone(),
        workspace: project.workspace.clone(),
        android_dir: project.android_dir.clone(),
        program: flutter,
        args,
        cwd: project.workspace.clone(),
        task,
        artifact: artifact.clone(),
        variant,
        flavor,
        application_id: project.application_id.clone(),
        toolchain: toolchain.clone(),
        fingerprint,
        output_dir,
        expected_extension: artifact,
        abis: project.abis.clone(),
        gradle_tuning: None,
    })
}

// ---- artifact discovery ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactStamp {
    pub path: PathBuf,
    pub mtime_ns: u128,
    pub size: u64,
}

fn mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn collect_outputs(dir: &Path, extension: &str, out: &mut Vec<ArtifactStamp>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_outputs(&path, extension, out);
        } else if file_type.is_file() {
            let matches_ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case(extension))
                .unwrap_or(false);
            if matches_ext {
                if let Ok(meta) = entry.metadata() {
                    out.push(ArtifactStamp {
                        path,
                        mtime_ns: mtime_ns(&meta),
                        size: meta.len(),
                    });
                }
            }
        }
    }
}

/// Snapshots matching artifacts under the plan's expected output directory.
/// Take this before running Gradle to avoid attributing stale outputs.
pub fn snapshot_outputs(plan: &BuildPlan) -> Vec<ArtifactStamp> {
    let mut out = Vec::new();
    collect_outputs(&plan.output_dir, &plan.expected_extension, &mut out);
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Artifacts that are new or modified relative to `before`.
pub fn discover_artifacts(plan: &BuildPlan, before: &[ArtifactStamp]) -> Vec<PathBuf> {
    let after = snapshot_outputs(plan);
    let mut found: Vec<PathBuf> = after
        .into_iter()
        .filter(|stamp| {
            !before.iter().any(|old| {
                old.path == stamp.path
                    && old.mtime_ns == stamp.mtime_ns
                    && old.size == stamp.size
            })
        })
        .map(|stamp| stamp.path)
        .collect();
    found.sort();
    found
}
