//! Artifact verification basics (H10, `docs/ANDROID-TOOLCHAIN.md`,
//! `docs/SECURITY.md`).
//!
//! Uses the official Android/JDK tooling as external processes (never custom
//! cryptography, never a shell):
//! - APK: `apksigner verify --verbose <apk>` (exit 0 means verified).
//! - AAB: `jarsigner -verify -strict <aab>`. Android signing certificates are
//!   self-signed (debug/upload keys), so jarsigner exits 4 ("jar verified,
//!   with signer errors") for valid archives without a trusted chain or
//!   timestamp. Verification accepts strict warning exits only when the output
//!   confirms `jar verified` and reports no unsigned entries/manifest or
//!   integrity error. Unsigned archives and unsigned/tampered entries fail.
//!
//! Tools are resolved from an explicit configured path first, then env
//! overrides, then the Android SDK `build-tools/<highest>/apksigner` and the
//! JDK's `bin/jarsigner` (or PATH). A missing tool is an explicit
//! `HOPE_TOOLCHAIN_MISSING` failure; a rejected or timed-out verification is
//! `HOPE_VERIFY_FAILED`. Callers must never report SUCCEEDED without these.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use hope_process::{ExitInfo, OwnedProcess, SpawnSpec, StdioMode};

pub const OUTPUT_EXCERPT_BYTES: usize = 2048;
const CAPTURE_LIMIT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactKind {
    Apk,
    Aab,
}

impl ArtifactKind {
    pub fn extension(&self) -> &'static str {
        match self {
            ArtifactKind::Apk => "apk",
            ArtifactKind::Aab => "aab",
        }
    }

    pub fn verifier_name(&self) -> &'static str {
        match self {
            ArtifactKind::Apk => "apksigner",
            ArtifactKind::Aab => "jarsigner",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerificationConfig {
    /// Explicit apksigner executable (takes precedence over env/SDK lookup).
    pub apksigner: Option<PathBuf>,
    /// Explicit jarsigner executable (takes precedence over env/JDK lookup).
    pub jarsigner: Option<PathBuf>,
    /// Android SDK root used to locate `build-tools/<ver>/apksigner`.
    pub android_sdk: Option<PathBuf>,
    /// JDK home used to locate `bin/jarsigner`.
    pub jdk_home: Option<PathBuf>,
    /// Optional explicit aapt2 path (default: env `HOPE_AAPT2` or SDK build-tools).
    pub aapt2: Option<PathBuf>,
    /// Optional explicit bundletool path (default: env `HOPE_BUNDLETOOL` or PATH).
    pub bundletool: Option<PathBuf>,
    /// Expected Android application ID when the coordinator planned the build.
    pub expected_application_id: Option<String>,
    /// Per-verifier timeout; a verifier that exceeds it is killed.
    pub timeout: Duration,
}

impl Default for VerificationConfig {
    fn default() -> Self {
        VerificationConfig {
            apksigner: None,
            jarsigner: None,
            android_sdk: None,
            jdk_home: None,
            aapt2: None,
            bundletool: None,
            expected_application_id: None,
            timeout: Duration::from_secs(30),
        }
    }
}

/// Metadata observed from the verified artifact. Absent tools/fields stay
/// `None`/empty (never fabricated); `bundletool_validated: None` means the
/// optional bundletool check was not configured/available.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactMetadata {
    #[serde(default)]
    pub application_id: Option<String>,
    #[serde(default)]
    pub version_code: Option<String>,
    #[serde(default)]
    pub version_name: Option<String>,
    #[serde(default)]
    pub abis: Vec<String>,
    #[serde(default)]
    pub signer_sha256: Vec<String>,
    #[serde(default)]
    pub bundletool_validated: Option<bool>,
    #[serde(default)]
    pub bundletool_output: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifiedArtifact {
    pub path: PathBuf,
    pub kind: ArtifactKind,
    pub size: u64,
    pub verifier: String,
    pub verifier_path: PathBuf,
    pub output_excerpt: String,
    #[serde(default)]
    pub metadata: ArtifactMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerificationError {
    ToolMissing {
        tool: &'static str,
        kind: ArtifactKind,
        searched: String,
    },
    Rejected {
        path: PathBuf,
        verifier: &'static str,
        exit: Option<ExitInfo>,
        output_excerpt: String,
        timed_out: bool,
    },
    ArtifactMissing {
        path: PathBuf,
    },
    UnsupportedKind {
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        message: String,
    },
}

impl VerificationError {
    /// Protocol error code: a missing toolchain is `HOPE_TOOLCHAIN_MISSING`;
    /// every other verification failure is `HOPE_VERIFY_FAILED`.
    pub fn code(&self) -> &'static str {
        match self {
            VerificationError::ToolMissing { .. } => "HOPE_TOOLCHAIN_MISSING",
            _ => "HOPE_VERIFY_FAILED",
        }
    }
}

impl fmt::Display for VerificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VerificationError::ToolMissing {
                tool,
                kind,
                searched,
            } => write!(
                f,
                "{tool} is required to verify {} artifacts but was not found ({searched})",
                kind.extension()
            ),
            VerificationError::Rejected {
                path,
                verifier,
                exit,
                output_excerpt,
                timed_out,
            } => {
                if *timed_out {
                    write!(f, "{verifier} timed out while verifying {}", path.display())
                } else {
                    let status = match exit {
                        Some(info) => match (info.code, info.signal) {
                            (Some(code), _) => format!("exit code {code}"),
                            (None, Some(sig)) => format!("signal {sig}"),
                            _ => "non-zero status".to_string(),
                        },
                        None => "no status".to_string(),
                    };
                    write!(
                        f,
                        "{verifier} rejected {} ({status}): {output_excerpt}",
                        path.display()
                    )
                }
            }
            VerificationError::ArtifactMissing { path } => {
                write!(f, "artifact {} does not exist or is not a regular file", path.display())
            }
            VerificationError::UnsupportedKind { path } => write!(
                f,
                "{} has no supported artifact extension (.apk or .aab)",
                path.display()
            ),
            VerificationError::Io { path, message } => {
                write!(f, "verification I/O error for {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for VerificationError {}

/// Infers artifact kind from the file extension.
pub fn infer_kind(path: &Path) -> Option<ArtifactKind> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("apk") {
        Some(ArtifactKind::Apk)
    } else if ext.eq_ignore_ascii_case("aab") {
        Some(ArtifactKind::Aab)
    } else {
        None
    }
}

fn is_executable_file(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

fn which(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn version_key(name: &str) -> Vec<(u64, String)> {
    // Sort "34.0.0" < "35.0.1" by numeric chunks first.
    let mut out = Vec::new();
    let mut digits = String::new();
    let mut letters = String::new();
    for ch in name.chars() {
        if ch.is_ascii_digit() {
            if !letters.is_empty() {
                out.push((0, std::mem::take(&mut letters)));
            }
            digits.push(ch);
        } else if ch.is_ascii_alphabetic() {
            if !digits.is_empty() {
                let n = digits.parse::<u64>().unwrap_or(0);
                out.push((n + 1, std::mem::take(&mut digits)));
            }
            letters.push(ch.to_ascii_lowercase());
        } else {
            if !digits.is_empty() {
                let n = digits.parse::<u64>().unwrap_or(0);
                out.push((n + 1, std::mem::take(&mut digits)));
            }
            if !letters.is_empty() {
                out.push((0, std::mem::take(&mut letters)));
            }
        }
    }
    if !digits.is_empty() {
        let n = digits.parse::<u64>().unwrap_or(0);
        out.push((n + 1, digits));
    }
    if !letters.is_empty() {
        out.push((0, letters));
    }
    out
}

/// Resolves `apksigner`: explicit path → `HOPE_APKSIGNER` → highest
/// `<android_sdk>/build-tools/<version>/apksigner`.
pub fn find_apksigner(
    android_sdk: Option<&Path>,
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if is_executable_file(path) {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "configured apksigner {} is not an executable file",
            path.display()
        ));
    }
    if let Some(env_path) = std::env::var_os("HOPE_APKSIGNER") {
        let path = PathBuf::from(env_path);
        if is_executable_file(&path) {
            return Ok(path);
        }
        return Err(format!(
            "HOPE_APKSIGNER points to {} which is not an executable file",
            path.display()
        ));
    }
    let mut searched = String::from(
        "checked --apksigner/HOPE_APKSIGNER and <android-sdk>/build-tools/*/apksigner",
    );
    if let Some(sdk) = android_sdk {
        let build_tools = sdk.join("build-tools");
        if let Ok(entries) = fs::read_dir(&build_tools) {
            let mut candidates: Vec<(Vec<(u64, String)>, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let bin = entry.path().join("apksigner");
                if is_executable_file(&bin) {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    candidates.push((version_key(&name), bin));
                }
            }
            candidates.sort_by(|a, b| a.0.cmp(&b.0));
            if let Some((_, best)) = candidates.pop() {
                return Ok(best);
            }
        }
        searched = format!("{} (searched in {})", searched, build_tools.display());
    } else {
        searched.push_str(" (no Android SDK path available)");
    }
    Err(searched)
}

/// Resolves `jarsigner`: explicit path → `HOPE_JARSIGNER` → `<jdk_home>/bin/jarsigner`
/// → `jarsigner` on PATH.
pub fn find_jarsigner(jdk_home: Option<&Path>, explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if is_executable_file(path) {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "configured jarsigner {} is not an executable file",
            path.display()
        ));
    }
    if let Some(env_path) = std::env::var_os("HOPE_JARSIGNER") {
        let path = PathBuf::from(env_path);
        if is_executable_file(&path) {
            return Ok(path);
        }
        return Err(format!(
            "HOPE_JARSIGNER points to {} which is not an executable file",
            path.display()
        ));
    }
    if let Some(home) = jdk_home {
        let candidate = home.join("bin").join("jarsigner");
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    if let Some(found) = which("jarsigner") {
        return Ok(found);
    }
    Err("checked --jarsigner/HOPE_JARSIGNER, <jdk-home>/bin/jarsigner and PATH".to_string())
}

fn sanitize_excerpt(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let cleaned: String = text
        .chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= OUTPUT_EXCERPT_BYTES {
        trimmed.to_string()
    } else {
        let mut end = OUTPUT_EXCERPT_BYTES;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &trimmed[..end])
    }
}

fn drain_stream<R: Read + Send + 'static>(mut reader: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut captured = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if captured.len() < CAPTURE_LIMIT_BYTES {
                        let room = CAPTURE_LIMIT_BYTES - captured.len();
                        let take = n.min(room);
                        captured.extend_from_slice(&buf[..take]);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        captured
    })
}

struct VerifierRun {
    exit: Option<ExitInfo>,
    output: String,
    timed_out: bool,
}

fn run_verifier(
    tool: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<VerifierRun, String> {
    let mut spec = SpawnSpec::new(tool)
        .stdin(StdioMode::Null)
        .stdout(StdioMode::Piped)
        .stderr(StdioMode::Piped);
    for arg in args {
        spec = spec.arg(arg.clone());
    }
    let mut process = OwnedProcess::spawn(&spec).map_err(|e| format!("failed to spawn {}: {e}", tool.display()))?;
    let stdout = process.take_stdout().ok_or_else(|| "no stdout pipe".to_string())?;
    let stderr = process.take_stderr().ok_or_else(|| "no stderr pipe".to_string())?;
    let out_handle = drain_stream(stdout);
    let err_handle = drain_stream(stderr);

    let deadline = Instant::now() + timeout;
    let (exit, timed_out) = loop {
        match process.try_wait() {
            Ok(Some(info)) => break (Some(info), false),
            Ok(None) => {}
            Err(e) => return Err(format!("wait failed: {e}")),
        }
        if Instant::now() >= deadline {
            let _ = process.cancel_with(Duration::from_millis(100), Duration::from_millis(500));
            break (process.exit_status().cloned(), true);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Verifier exited (or was killed): close pipes by dropping the process handle
    // before joining the drain threads.
    drop(process);
    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let mut combined = stdout_bytes;
    if !stderr_bytes.is_empty() {
        if !combined.is_empty() {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&stderr_bytes);
    }
    Ok(VerifierRun {
        exit,
        output: sanitize_excerpt(&combined),
        timed_out,
    })
}

fn excerpt_marks_unsigned(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("unsigned")
        || lower.contains("not signed")
        || lower.contains("no manifest")
        || lower.contains("verification failed")
        || lower.contains("does not verify")
        || lower.contains("jar will be treated as unsigned")
        || lower.contains("digest error")
        || lower.contains("securityexception")
        || lower.contains("zip exception")
}

fn find_aapt2(sdk: Option<&Path>, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if is_executable_file(p) {
            return Some(p.to_path_buf());
        }
    }
    if let Some(env_path) = std::env::var_os("HOPE_AAPT2").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    let sdk = sdk?;
    let entries = fs::read_dir(sdk.join("build-tools")).ok()?;
    let mut candidates: Vec<(Vec<(u64, String)>, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let bin = entry.path().join("aapt2");
        if is_executable_file(&bin) {
            candidates.push((version_key(&entry.file_name().to_string_lossy()), bin));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.pop().map(|(_, p)| p)
}

fn find_bundletool(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if is_executable_file(p) || (p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jar")) {
            return Some(p.to_path_buf());
        }
    }
    if let Some(env_path) = std::env::var_os("HOPE_BUNDLETOOL").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        if is_executable_file(&p) || p.is_file() {
            return Some(p);
        }
    }
    which("bundletool")
}

fn quoted_value(text: &str, key: &str) -> Option<String> {
    let marker = format!("{key}='");
    let start = text.find(&marker)? + marker.len();
    let rest = &text[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

fn parse_badging(output: &str) -> ArtifactMetadata {
    let mut meta = ArtifactMetadata::default();
    for line in output.lines() {
        if line.starts_with("package:") {
            meta.application_id = quoted_value(line, "name");
            meta.version_code = quoted_value(line, "versionCode");
            meta.version_name = quoted_value(line, "versionName");
        } else if line.starts_with("native-code:") {
            let mut rest = line;
            while let Some(start) = rest.find('\'') {
                let after = &rest[start + 1..];
                let Some(end) = after.find('\'') else { break };
                let abi = &after[..end];
                if !abi.is_empty() {
                    meta.abis.push(abi.to_string());
                }
                rest = &after[end + 1..];
            }
        }
    }
    meta
}

fn parse_signer_digests(output: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in output.lines() {
        if line.contains("certificate SHA-256 digest:") {
            if let Some((_, digest)) = line.split_once("digest:") {
                let digest = digest.trim();
                if !digest.is_empty() && !out.iter().any(|d| d == digest) {
                    out.push(digest.to_string());
                }
            }
        }
    }
    out
}

fn disallowed_output(path: &Path, verifier: &'static str, excerpt: String) -> VerificationError {
    VerificationError::Rejected {
        path: path.to_path_buf(),
        verifier,
        exit: None,
        output_excerpt: excerpt,
        timed_out: false,
    }
}

/// Verifies one artifact with the official tool for its kind.
pub fn verify_artifact(
    path: &Path,
    kind: ArtifactKind,
    config: &VerificationConfig,
) -> Result<VerifiedArtifact, VerificationError> {
    let meta = fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            VerificationError::ArtifactMissing {
                path: path.to_path_buf(),
            }
        } else {
            VerificationError::Io {
                path: path.to_path_buf(),
                message: e.to_string(),
            }
        }
    })?;
    if !meta.is_file() {
        return Err(VerificationError::ArtifactMissing {
            path: path.to_path_buf(),
        });
    }
    let size = meta.len();

    match kind {
        ArtifactKind::Apk => {
            let tool = find_apksigner(config.android_sdk.as_deref(), config.apksigner.as_deref())
                .map_err(|searched| VerificationError::ToolMissing {
                    tool: "apksigner",
                    kind,
                    searched,
                })?;
            let args = vec![
                OsString::from("verify"),
                OsString::from("--verbose"),
                OsString::from("--print-certs"),
                path.as_os_str().to_os_string(),
            ];
            let run = run_verifier(&tool, &args, config.timeout).map_err(|message| {
                VerificationError::ToolMissing {
                    tool: "apksigner",
                    kind,
                    searched: message,
                }
            })?;
            let exit_code = run.exit.as_ref().and_then(|e| e.code);
            if !run.timed_out && exit_code == Some(0) {
                let mut metadata = ArtifactMetadata {
                    signer_sha256: parse_signer_digests(&run.output),
                    ..ArtifactMetadata::default()
                };
                let aapt2 = find_aapt2(config.android_sdk.as_deref(), config.aapt2.as_deref());
                let aapt2_available = aapt2.is_some();
                if let Some(aapt2) = aapt2 {
                    let aapt_args = vec![
                        OsString::from("dump"),
                        OsString::from("badging"),
                        path.as_os_str().to_os_string(),
                    ];
                    if let Ok(meta_run) = run_verifier(&aapt2, &aapt_args, config.timeout) {
                        if meta_run.exit.as_ref().and_then(|e| e.code) == Some(0) {
                            let parsed = parse_badging(&meta_run.output);
                            metadata.application_id = parsed.application_id;
                            metadata.version_code = parsed.version_code;
                            metadata.version_name = parsed.version_name;
                            metadata.abis = parsed.abis;
                        }
                    }
                }
                if let Some(expected) = &config.expected_application_id {
                    match &metadata.application_id {
                        Some(actual) if actual == expected => {}
                        Some(actual) => {
                            return Err(disallowed_output(
                                path,
                                "aapt2",
                                format!("application id mismatch: expected {expected}, got {actual}"),
                            ));
                        }
                        None => {
                            if aapt2_available {
                                return Err(disallowed_output(
                                    path,
                                    "aapt2",
                                    format!(
                                        "cannot confirm application id {expected}: aapt2 badging unavailable or unparseable"
                                    ),
                                ));
                            }
                        }
                    }
                }
                Ok(VerifiedArtifact {
                    path: path.to_path_buf(),
                    kind,
                    size,
                    verifier: "apksigner".to_string(),
                    verifier_path: tool,
                    output_excerpt: run.output,
                    metadata,
                })
            } else {
                Err(VerificationError::Rejected {
                    path: path.to_path_buf(),
                    verifier: "apksigner",
                    exit: run.exit,
                    output_excerpt: run.output,
                    timed_out: run.timed_out,
                })
            }
        }
        ArtifactKind::Aab => {
            let tool = find_jarsigner(config.jdk_home.as_deref(), config.jarsigner.as_deref())
                .map_err(|searched| VerificationError::ToolMissing {
                    tool: "jarsigner",
                    kind,
                    searched,
                })?;
            let args = vec![
                OsString::from("-verify"),
                OsString::from("-strict"),
                path.as_os_str().to_os_string(),
            ];
            let run = run_verifier(&tool, &args, config.timeout).map_err(|message| {
                VerificationError::ToolMissing {
                    tool: "jarsigner",
                    kind,
                    searched: message,
                }
            })?;
            let exit_code = run.exit.as_ref().and_then(|e| e.code);
            let unsigned = excerpt_marks_unsigned(&run.output);
            let verified_marker = run.output.to_ascii_lowercase().contains("jar verified");
            // jarsigner -strict warning bitmask for self-signed Android certs /
            // missing timestamp (4) and related warning classes (8/12). Exit 1/2
            // (I/O, zip, digest errors) and 16/20 (unsigned entries) still fail;
            // unsigned/error output markers are rejected above regardless of code.
            let warning_exit_ok = matches!(exit_code, Some(0) | Some(4) | Some(8) | Some(12));
            if !run.timed_out && verified_marker && warning_exit_ok && !unsigned {
                let mut metadata = ArtifactMetadata::default();
                if let Some(bundletool) = find_bundletool(config.bundletool.as_deref()) {
                    let (program, prefix): (OsString, Vec<OsString>) = if bundletool
                        .extension()
                        .and_then(|e| e.to_str())
                        == Some("jar")
                    {
                        let java = config
                            .jdk_home
                            .as_ref()
                            .map(|h| h.join("bin/java"))
                            .filter(|p| is_executable_file(p))
                            .or_else(|| which("java"))
                            .ok_or_else(|| VerificationError::ToolMissing {
                                tool: "bundletool",
                                kind,
                                searched: "java not found for jar-based bundletool".to_string(),
                            })?;
                        (
                            java.into_os_string(),
                            vec![OsString::from("-jar"), bundletool.clone().into_os_string()],
                        )
                    } else {
                        (bundletool.clone().into_os_string(), Vec::new())
                    };
                    let mut bt_args = prefix;
                    bt_args.push(OsString::from("validate"));
                    bt_args.push(OsString::from("--bundle"));
                    bt_args.push(path.as_os_str().to_os_string());
                    let bt_run = run_verifier(Path::new(&program), &bt_args, config.timeout)
                        .map_err(|message| VerificationError::ToolMissing {
                            tool: "bundletool",
                            kind,
                            searched: message,
                        })?;
                    let bt_ok = bt_run.exit.as_ref().and_then(|e| e.code) == Some(0);
                    metadata.bundletool_validated = Some(bt_ok);
                    metadata.bundletool_output = Some(bt_run.output.clone());
                    if !bt_ok || bt_run.timed_out {
                        return Err(VerificationError::Rejected {
                            path: path.to_path_buf(),
                            verifier: "bundletool",
                            exit: bt_run.exit,
                            output_excerpt: bt_run.output,
                            timed_out: bt_run.timed_out,
                        });
                    }
                }
                Ok(VerifiedArtifact {
                    path: path.to_path_buf(),
                    kind,
                    size,
                    verifier: "jarsigner".to_string(),
                    verifier_path: tool,
                    output_excerpt: run.output,
                    metadata,
                })
            } else {
                Err(VerificationError::Rejected {
                    path: path.to_path_buf(),
                    verifier: "jarsigner",
                    exit: run.exit,
                    output_excerpt: run.output,
                    timed_out: run.timed_out,
                })
            }
        }
    }
}

/// Verifies artifacts in order, stopping at the first failure.
pub fn verify_artifacts(
    artifacts: &[(PathBuf, ArtifactKind)],
    config: &VerificationConfig,
) -> Result<Vec<VerifiedArtifact>, VerificationError> {
    let mut out = Vec::with_capacity(artifacts.len());
    for (path, kind) in artifacts {
        out.push(verify_artifact(path, *kind, config)?);
    }
    Ok(out)
}

/// Verifies one artifact, inferring its kind from the extension.
pub fn verify_path(path: &Path, config: &VerificationConfig) -> Result<VerifiedArtifact, VerificationError> {
    let kind = infer_kind(path).ok_or_else(|| VerificationError::UnsupportedKind {
        path: path.to_path_buf(),
    })?;
    verify_artifact(path, kind, config)
}
