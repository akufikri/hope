//! Artifact verification tests using the fake apksigner/jarsigner scripts in
//! fixtures/fake-toolchain (no real Android SDK or JDK required).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hope_artifact::{
    find_apksigner, find_jarsigner, infer_kind, verify_artifact, verify_artifacts, verify_path,
    ArtifactKind, VerificationConfig, VerificationError,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../..")
        .canonicalize()
        .unwrap()
}

fn fake_apksigner() -> PathBuf {
    repo_root().join("fixtures/fake-toolchain/fake-sdk/build-tools/34.0.0/apksigner")
}

fn fake_jarsigner() -> PathBuf {
    repo_root().join("fixtures/fake-toolchain/fake-jdk/bin/jarsigner")
}

fn config() -> VerificationConfig {
    VerificationConfig {
        apksigner: Some(fake_apksigner()),
        jarsigner: Some(fake_jarsigner()),
        android_sdk: None,
        jdk_home: None,
        aapt2: None,
        bundletool: None,
        expected_application_id: None,
        timeout: Duration::from_secs(10),
    }
}

fn write_artifact(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, content).unwrap();
    path
}

#[test]
fn apksigner_accepts_valid_marker_apk() {
    let dir = tempfile::tempdir().unwrap();
    let apk = write_artifact(dir.path(), "app-release.apk", "PK-VALID-APK fixture artifact\n");
    let verified = verify_artifact(&apk, ArtifactKind::Apk, &config()).unwrap();
    assert_eq!(verified.path, apk);
    assert_eq!(verified.kind, ArtifactKind::Apk);
    assert_eq!(verified.verifier, "apksigner");
    assert_eq!(verified.verifier_path, fake_apksigner());
    assert!(verified.size > 0);
    assert!(verified.output_excerpt.contains("Verifies"), "excerpt: {}", verified.output_excerpt);
}

#[test]
fn apksigner_rejects_unsigned_and_corrupt_apk() {
    let dir = tempfile::tempdir().unwrap();
    for (name, content, needle) in [
        ("unsigned.apk", "UNSIGNED fixture artifact\n", "DOES NOT VERIFY"),
        ("corrupt.apk", "INVALID-CORRUPT fixture artifact\n", "DOES NOT VERIFY"),
    ] {
        let apk = write_artifact(dir.path(), name, content);
        let err = verify_artifact(&apk, ArtifactKind::Apk, &config()).unwrap_err();
        match &err {
            VerificationError::Rejected {
                path,
                verifier,
                exit,
                output_excerpt,
                timed_out,
            } => {
                assert_eq!(path, &apk);
                assert_eq!(*verifier, "apksigner");
                assert_eq!(exit.as_ref().and_then(|e| e.code), Some(1));
                assert!(!*timed_out);
                assert!(output_excerpt.contains(needle), "excerpt: {output_excerpt}");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
        assert_eq!(err.code(), "HOPE_VERIFY_FAILED");
    }
}

#[test]
fn jarsigner_accepts_valid_aab_and_rejects_unsigned() {
    let dir = tempfile::tempdir().unwrap();
    let valid = write_artifact(dir.path(), "app-release.aab", "AAB-VERIFIED fixture archive\n");
    let verified = verify_artifact(&valid, ArtifactKind::Aab, &config()).unwrap();
    assert_eq!(verified.verifier, "jarsigner");
    assert_eq!(verified.verifier_path, fake_jarsigner());
    assert!(verified.output_excerpt.contains("jar verified"));

    let unsigned = write_artifact(dir.path(), "unsigned.aab", "UNSIGNED archive\n");
    let err = verify_artifact(&unsigned, ArtifactKind::Aab, &config()).unwrap_err();
    assert!(matches!(err, VerificationError::Rejected { .. }));
    assert_eq!(err.code(), "HOPE_VERIFY_FAILED");
    assert!(err.to_string().contains("unsigned"));
}

#[test]
fn jarsigner_output_mentioning_unsigned_is_rejected_even_with_exit_zero() {
    // A verifier that exits 0 but reports an unsigned archive must not pass.
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("jarsigner");
    fs::write(
        &script,
        "#!/bin/sh\necho 'jar is unsigned.'\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let aab = write_artifact(dir.path(), "fake.aab", "AAB-VERIFIED text\n");
    let cfg = VerificationConfig {
        jarsigner: Some(script),
        ..config()
    };
    let err = verify_artifact(&aab, ArtifactKind::Aab, &cfg).unwrap_err();
    match err {
        VerificationError::Rejected { output_excerpt, .. } => {
            assert!(output_excerpt.contains("unsigned"), "{output_excerpt}");
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
}

#[test]
fn jarsigner_strict_warnings_for_self_signed_android_aab_are_accepted() {
    // Real jarsigner -verify -strict exits 4 for Android debug/upload-signed AABs
    // because the signing certificate is self-signed and lacks a timestamp.
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("jarsigner");
    fs::write(
        &script,
        "#!/bin/sh\ncat <<'OUT'\njar verified, with signer errors.\nThis jar contains entries whose signer certificate is self-signed.\nThis jar contains signatures that do not include a timestamp.\nOUT\nexit 4\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let aab = write_artifact(dir.path(), "app-release.aab", "real signed bundle\n");
    let cfg = VerificationConfig {
        jarsigner: Some(script),
        ..config()
    };
    let verified = verify_artifact(&aab, ArtifactKind::Aab, &cfg).unwrap();
    assert!(verified.output_excerpt.contains("jar verified, with signer errors"));
}

#[test]
fn jarsigner_unsigned_entries_and_digest_errors_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let aab = write_artifact(dir.path(), "app-release.aab", "tampered bundle\n");

    let unsigned_entries = dir.path().join("jarsigner-unsigned-entries");
    fs::write(
        &unsigned_entries,
        "#!/bin/sh\ncat <<'OUT'\njar verified, with signer errors.\nThis jar contains unsigned entries which have not been integrity-checked.\nOUT\nexit 20\n",
    )
    .unwrap();
    fs::set_permissions(&unsigned_entries, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = VerificationConfig {
        jarsigner: Some(unsigned_entries),
        ..config()
    };
    let err = verify_artifact(&aab, ArtifactKind::Aab, &cfg).unwrap_err();
    match err {
        VerificationError::Rejected { ref output_excerpt, .. } => {
            assert!(output_excerpt.contains("unsigned entries"), "{output_excerpt}");
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    assert_eq!(err.code(), "HOPE_VERIFY_FAILED");

    let digest_error = dir.path().join("jarsigner-digest-error");
    fs::write(
        &digest_error,
        "#!/bin/sh\necho 'jarsigner: java.lang.SecurityException: SHA-256 digest error for base/dex/classes.dex' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&digest_error, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = VerificationConfig {
        jarsigner: Some(digest_error),
        ..config()
    };
    let err = verify_artifact(&aab, ArtifactKind::Aab, &cfg).unwrap_err();
    assert!(matches!(err, VerificationError::Rejected { .. }));
    assert!(err.to_string().contains("digest error"), "{err}");
}

#[test]
fn missing_tools_fail_with_toolchain_missing_code() {
    let dir = tempfile::tempdir().unwrap();
    let apk = write_artifact(dir.path(), "app.apk", "PK-VALID-APK x\n");
    let cfg = VerificationConfig {
        apksigner: Some(dir.path().join("no-such-apksigner")),
        jarsigner: Some(dir.path().join("no-such-jarsigner")),
        android_sdk: None,
        jdk_home: None,
        aapt2: None,
        bundletool: None,
        expected_application_id: None,
        timeout: Duration::from_secs(5),
    };
    let err = verify_artifact(&apk, ArtifactKind::Apk, &cfg).unwrap_err();
    match &err {
        VerificationError::ToolMissing { tool, kind, searched } => {
            assert_eq!(*tool, "apksigner");
            assert_eq!(*kind, ArtifactKind::Apk);
            assert!(searched.contains("no-such-apksigner"), "{searched}");
        }
        other => panic!("expected ToolMissing, got {other:?}"),
    }
    assert_eq!(err.code(), "HOPE_TOOLCHAIN_MISSING");

    let aab = write_artifact(dir.path(), "app.aab", "AAB-VERIFIED x\n");
    let err = verify_artifact(&aab, ArtifactKind::Aab, &cfg).unwrap_err();
    assert!(matches!(
        err,
        VerificationError::ToolMissing {
            tool: "jarsigner",
            kind: ArtifactKind::Aab,
            ..
        }
    ));
    assert_eq!(err.code(), "HOPE_TOOLCHAIN_MISSING");
}

#[test]
fn missing_artifact_and_unsupported_extension_are_explicit_failures() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.apk");
    let err = verify_path(&missing, &config()).unwrap_err();
    assert!(matches!(err, VerificationError::ArtifactMissing { .. }));
    assert_eq!(err.code(), "HOPE_VERIFY_FAILED");

    let other = write_artifact(dir.path(), "app.zip", "PK-VALID-APK x\n");
    let err = verify_path(&other, &config()).unwrap_err();
    assert!(matches!(err, VerificationError::UnsupportedKind { .. }));
    assert_eq!(err.code(), "HOPE_VERIFY_FAILED");
    assert!(infer_kind(&other).is_none());
    assert_eq!(infer_kind(&dir.path().join("a.APK")), Some(ArtifactKind::Apk));
    assert_eq!(infer_kind(&dir.path().join("a.aab")), Some(ArtifactKind::Aab));
}

#[test]
fn verify_artifacts_stops_at_first_failure() {
    let dir = tempfile::tempdir().unwrap();
    let good = write_artifact(dir.path(), "good.apk", "PK-VALID-APK\n");
    let bad = write_artifact(dir.path(), "bad.apk", "UNSIGNED\n");
    let cfg = config();
    let ok = verify_artifacts(
        &[
            (good.clone(), ArtifactKind::Apk),
            (write_artifact(dir.path(), "good2.apk", "PK-VALID-APK 2\n"), ArtifactKind::Apk),
        ],
        &cfg,
    )
    .unwrap();
    assert_eq!(ok.len(), 2);

    let err = verify_artifacts(
        &[(good, ArtifactKind::Apk), (bad.clone(), ArtifactKind::Apk)],
        &cfg,
    )
    .unwrap_err();
    match err {
        VerificationError::Rejected { path, .. } => assert_eq!(path, bad),
        other => panic!("expected Rejected, got {other:?}"),
    }
}

#[test]
fn verifier_timeout_kills_tool_and_fails_verification() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("slow-apksigner");
    fs::write(&script, "#!/bin/sh\nsleep 30\necho never\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let apk = write_artifact(dir.path(), "app.apk", "PK-VALID-APK\n");
    let cfg = VerificationConfig {
        apksigner: Some(script),
        timeout: Duration::from_millis(150),
        ..config()
    };
    let started = Instant::now();
    let err = verify_artifact(&apk, ArtifactKind::Apk, &cfg).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(3), "timeout must be bounded");
    match err {
        VerificationError::Rejected { timed_out, exit, .. } => {
            assert!(timed_out);
            let _ = exit;
        }
        other => panic!("expected Rejected timeout, got {other:?}"),
    }
}

#[test]
fn tool_paths_are_passed_as_argv_without_shell_interpretation() {
    let dir = tempfile::tempdir().unwrap();
    let marker_name = format!("hope_shell_pwned_{}", std::process::id());
    let second_name = format!("hope_shell_x_{}", std::process::id());
    // Spaces, semicolons, `$(...)` and a command in the artifact file name must
    // be treated as literal argv by the verifier invocation.
    let weird = dir.path().join(format!(
        "my app; touch {marker_name}; $(touch {second_name}).apk"
    ));
    fs::write(&weird, "PK-VALID-APK weird name\n").unwrap();
    let verified = verify_path(&weird, &config()).unwrap();
    assert_eq!(verified.path, weird);
    assert!(
        !Path::new(&marker_name).exists() && !dir.path().join(&marker_name).exists(),
        "shell metacharacters in paths must not execute"
    );
    assert!(!Path::new(&second_name).exists() && !dir.path().join(&second_name).exists());
}

#[test]
fn tool_resolution_prefers_highest_build_tools_version_and_jdk_home() {
    let dir = tempfile::tempdir().unwrap();
    let sdk = dir.path().join("sdk");
    for version in ["34.0.0", "35.0.1", "9.0.1"] {
        let bin_dir = sdk.join("build-tools").join(version);
        fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("apksigner");
        fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // A non-executable file in a newer directory must be ignored.
    let newer = sdk.join("build-tools").join("99.0.0");
    fs::create_dir_all(&newer).unwrap();
    fs::write(newer.join("apksigner"), "not executable").unwrap();
    let resolved = find_apksigner(Some(&sdk), None).unwrap();
    assert_eq!(resolved, sdk.join("build-tools/35.0.1/apksigner"));

    let jdk = dir.path().join("jdk");
    fs::create_dir_all(jdk.join("bin")).unwrap();
    let jarsigner = jdk.join("bin/jarsigner");
    fs::write(&jarsigner, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&jarsigner, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(find_jarsigner(Some(&jdk), None).unwrap(), jarsigner);

    // Explicit config wins over SDK lookup.
    let explicit = dir.path().join("explicit-apksigner");
    fs::write(&explicit, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&explicit, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(find_apksigner(Some(&sdk), Some(&explicit)).unwrap(), explicit);
    assert!(find_apksigner(Some(&sdk), Some(&dir.path().join("missing"))).is_err());
}

#[test]
fn resolves_tools_from_sdk_and_jdk_through_verification_config() {
    let dir = tempfile::tempdir().unwrap();
    let apk = write_artifact(dir.path(), "app.apk", "PK-VALID-APK sdk\n");
    let aab = write_artifact(dir.path(), "app.aab", "AAB-VERIFIED sdk\n");
    let cfg = VerificationConfig {
        apksigner: None,
        jarsigner: None,
        android_sdk: Some(repo_root().join("fixtures/fake-toolchain/fake-sdk")),
        jdk_home: Some(repo_root().join("fixtures/fake-toolchain/fake-jdk")),
        aapt2: None,
        bundletool: None,
        expected_application_id: None,
        timeout: Duration::from_secs(10),
    };
    let apk_res = verify_artifact(&apk, ArtifactKind::Apk, &cfg).unwrap();
    assert_eq!(apk_res.verifier, "apksigner");
    let aab_res = verify_artifact(&aab, ArtifactKind::Aab, &cfg).unwrap();
    assert_eq!(aab_res.verifier, "jarsigner");
    drop(dir);
}


#[test]
fn apk_metadata_checks_application_id_and_records_versions_and_abis() {
    let dir = tempfile::tempdir().unwrap();
    let apk = write_artifact(dir.path(), "app.apk", "PK-VALID-APK meta\n");
    let aapt2 = dir.path().join("aapt2");
    fs::write(
        &aapt2,
        "#!/bin/sh\ncat <<'OUT'\npackage: name='com.hope.real' versionCode='7' versionName='1.2.3'\nnative-code: 'arm64-v8a' 'armeabi-v7a'\nOUT\n",
    )
    .unwrap();
    fs::set_permissions(&aapt2, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = VerificationConfig {
        aapt2: Some(aapt2),
        expected_application_id: Some("com.hope.real".to_string()),
        ..config()
    };
    let verified = verify_artifact(&apk, ArtifactKind::Apk, &cfg).unwrap();
    assert_eq!(verified.metadata.application_id.as_deref(), Some("com.hope.real"));
    assert_eq!(verified.metadata.version_code.as_deref(), Some("7"));
    assert_eq!(verified.metadata.version_name.as_deref(), Some("1.2.3"));
    assert_eq!(verified.metadata.abis, vec!["arm64-v8a", "armeabi-v7a"]);

    let mismatch = VerificationConfig {
        expected_application_id: Some("com.other.app".to_string()),
        ..cfg
    };
    let err = verify_artifact(&apk, ArtifactKind::Apk, &mismatch).unwrap_err();
    assert_eq!(err.code(), "HOPE_VERIFY_FAILED");
    assert!(err.to_string().contains("application id mismatch"), "{err}");
}

#[test]
fn aab_bundletool_validation_is_recorded_and_failure_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let aab = write_artifact(dir.path(), "app.aab", "AAB-VERIFIED bundle\n");
    let bundletool = dir.path().join("bundletool");
    fs::write(
        &bundletool,
        "#!/bin/sh\nif [ \"$1\" = validate ] && [ \"$2\" = --bundle ]; then echo 'bundle validated'; exit 0; fi\nexit 2\n",
    )
    .unwrap();
    fs::set_permissions(&bundletool, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = VerificationConfig {
        bundletool: Some(bundletool.clone()),
        ..config()
    };
    let verified = verify_artifact(&aab, ArtifactKind::Aab, &cfg).unwrap();
    assert_eq!(verified.metadata.bundletool_validated, Some(true));
    assert!(verified.metadata.bundletool_output.unwrap_or_default().contains("bundle validated"));

    fs::write(&bundletool, "#!/bin/sh\necho 'invalid bundle' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&bundletool, fs::Permissions::from_mode(0o755)).unwrap();
    let err = verify_artifact(&aab, ArtifactKind::Aab, &cfg).unwrap_err();
    assert_eq!(err.code(), "HOPE_VERIFY_FAILED");
    assert!(err.to_string().contains("invalid bundle"), "{err}");
}
