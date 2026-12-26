//! RN/Expo adapter tests: read-only detection, flavors/ABIs, toolchain
//! resolution, Gradle task planning and artifact discovery against fixtures/.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use hope_adapters::{
    detect_rn_expo, discover_artifacts, plan_build, resolve_toolchain, snapshot_outputs,
    AdapterError, PlanRequest, ToolchainOverrides,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../..")
        .canonicalize()
        .unwrap()
}

fn fixture(name: &str) -> PathBuf {
    repo_root().join("fixtures").join(name)
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let meta = fs::symlink_metadata(&src).unwrap();
        if meta.is_dir() {
            copy_dir(&src, &dst);
        } else {
            fs::copy(&src, &dst).unwrap();
            fs::set_permissions(&dst, fs::Permissions::from_mode(meta.permissions().mode())).unwrap();
        }
    }
}

fn fixture_overrides() -> ToolchainOverrides {
    ToolchainOverrides {
        android_sdk: Some(fixture("fake-toolchain/fake-sdk")),
        jdk_home: Some(fixture("fake-toolchain/fake-jdk")),
        apksigner: None,
        jarsigner: None,
    }
}

fn tree_snapshot(root: &Path) -> Vec<(PathBuf, u64, u128)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64, u128)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                walk(&path, out);
            } else {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                out.push((path, meta.len(), mtime));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

#[test]
fn detects_rn_expo_project_read_only() {
    let workspace = fixture("rn-expo-app");
    let before = tree_snapshot(&workspace);
    let project = detect_rn_expo(&workspace, None).unwrap();
    assert_eq!(project.adapter, "rn-expo");
    assert_eq!(project.adapter_version, "1");
    assert_eq!(project.framework, "expo");
    assert_eq!(project.package_name.as_deref(), Some("hope-fixture-app"));
    assert_eq!(project.application_id.as_deref(), Some("com.hope.fixture"));
    assert!(project.flavors.is_empty());
    assert!(project.build_types.contains(&"release".to_string()));
    assert!(project.build_types.contains(&"debug".to_string()));
    assert!(project.abis.is_empty());
    assert_eq!(project.gradlew, project.android_dir.join("gradlew"));
    assert!(project.gradlew.is_file());

    // Explicit framework selection when both expo and react-native deps exist.
    assert_eq!(
        detect_rn_expo(&workspace, Some("react-native")).unwrap().framework,
        "react-native"
    );
    assert_eq!(detect_rn_expo(&workspace, Some("expo")).unwrap().framework, "expo");
    assert_eq!(detect_rn_expo(&workspace, Some("auto")).unwrap().framework, "expo");

    // Planning is read-only too.
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();
    let _plan = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: Some("release".into()),
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    let after = tree_snapshot(&workspace);
    assert_eq!(before, after, "detect/plan must not mutate the project");
}

#[test]
fn detects_flavors_build_types_and_abi_filters() {
    let workspace = fixture("rn-expo-flavored");
    let project = detect_rn_expo(&workspace, None).unwrap();
    assert_eq!(project.framework, "react-native");
    assert_eq!(project.application_id.as_deref(), Some("com.hope.fixture.flavored"));
    assert_eq!(project.flavors, vec!["free".to_string(), "paid".to_string()]);
    assert_eq!(project.abis, vec!["arm64-v8a".to_string(), "armeabi-v7a".to_string()]);
    assert!(project.build_types.contains(&"release".to_string()));
    assert!(project.build_types.contains(&"debug".to_string()));
}

#[test]
fn rejects_unsupported_projects_explicitly() {
    // Empty directory.
    let dir = tempfile::tempdir().unwrap();
    let err = detect_rn_expo(dir.path(), None).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("package.json"), "{err}");

    // package.json without RN/Expo dependencies.
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"plain-web","dependencies":{"react":"18"}}"#,
    )
    .unwrap();
    let err = detect_rn_expo(dir.path(), None).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("not a React Native or Expo project"), "{err}");

    // Expo project without a generated android/ dir: no silent prebuild.
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"expo-no-native","dependencies":{"expo":"~50.0.0","react-native":"0.73.0"}}"#,
    )
    .unwrap();
    let err = detect_rn_expo(dir.path(), None).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("prebuild"), "{err}");

    // android/ without gradlew.
    fs::create_dir_all(dir.path().join("android")).unwrap();
    let err = detect_rn_expo(dir.path(), None).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("gradlew"), "{err}");

    // Non-executable gradlew.
    fs::write(dir.path().join("android/gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(
        dir.path().join("android/gradlew"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let err = detect_rn_expo(dir.path(), None).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("not executable"), "{err}");

    // Explicit framework mismatch.
    let workspace = fixture("rn-expo-flavored");
    let err = detect_rn_expo(&workspace, Some("expo")).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    let err = detect_rn_expo(&workspace, Some("flutter")).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");

    // Symlinked android/ directory is refused.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("package.json"),
        r#"{"name":"x","dependencies":{"react-native":"0.73.0"}}"#,
    )
    .unwrap();
    let real = tempfile::tempdir().unwrap();
    fs::write(real.path().join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(real.path().join("gradlew"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(real.path(), tmp.path().join("android")).unwrap();
    let err = detect_rn_expo(tmp.path(), None).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("symlink"), "{err}");
}

#[test]
fn resolves_toolchain_from_fixture_overrides() {
    let workspace = fixture("rn-expo-app");
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();
    let fake_root = fixture("fake-toolchain");
    assert_eq!(
        toolchain.android_sdk,
        fake_root.join("fake-sdk").canonicalize().unwrap()
    );
    assert_eq!(
        toolchain.java_home,
        Some(fake_root.join("fake-jdk").canonicalize().unwrap())
    );
    assert_eq!(toolchain.java, Some(fake_root.join("fake-jdk/bin/java")));
    assert_eq!(toolchain.gradlew, workspace.join("android/gradlew"));
    assert_eq!(
        toolchain.apksigner,
        Some(fake_root.join("fake-sdk/build-tools/34.0.0/apksigner"))
    );
    assert_eq!(toolchain.jarsigner, Some(fake_root.join("fake-jdk/bin/jarsigner")));
}

#[test]
fn toolchain_resolution_reports_missing_tools_explicitly() {
    let workspace = fixture("rn-expo-app");
    let dir = tempfile::tempdir().unwrap();

    let missing_sdk = ToolchainOverrides {
        android_sdk: Some(dir.path().join("no-sdk")),
        jdk_home: Some(fixture("fake-toolchain/fake-jdk")),
        ..ToolchainOverrides::default()
    };
    let err = resolve_toolchain(&workspace, &missing_sdk).unwrap_err();
    assert!(matches!(err, AdapterError::ToolchainMissing(_)));
    assert_eq!(err.code(), "HOPE_TOOLCHAIN_MISSING");
    assert!(err.to_string().contains("--android-sdk"), "{err}");

    // SDK directory without platforms/android-*/android.jar.
    let empty_sdk = dir.path().join("empty-sdk");
    fs::create_dir_all(empty_sdk.join("platforms")).unwrap();
    let err = resolve_toolchain(
        &workspace,
        &ToolchainOverrides {
            android_sdk: Some(empty_sdk),
            jdk_home: Some(fixture("fake-toolchain/fake-jdk")),
            ..ToolchainOverrides::default()
        },
    )
    .unwrap_err();
    assert_eq!(err.code(), "HOPE_TOOLCHAIN_MISSING");
    assert!(err.to_string().contains("android.jar"), "{err}");

    let missing_jdk = ToolchainOverrides {
        android_sdk: Some(fixture("fake-toolchain/fake-sdk")),
        jdk_home: Some(dir.path().join("no-jdk")),
        ..ToolchainOverrides::default()
    };
    let err = resolve_toolchain(&workspace, &missing_jdk).unwrap_err();
    assert_eq!(err.code(), "HOPE_TOOLCHAIN_MISSING");
    assert!(err.to_string().contains("--jdk-home"), "{err}");

    // Explicit verifier override pointing at a missing file fails closed.
    let bad_verifier = ToolchainOverrides {
        apksigner: Some(dir.path().join("missing-apksigner")),
        ..fixture_overrides()
    };
    let err = resolve_toolchain(&workspace, &bad_verifier).unwrap_err();
    assert_eq!(err.code(), "HOPE_TOOLCHAIN_MISSING");
    assert!(err.to_string().contains("--apksigner"), "{err}");
}

#[test]
fn local_properties_sdk_dir_is_used_when_env_is_absent() {
    if std::env::var_os("ANDROID_HOME").is_some()
        || std::env::var_os("ANDROID_SDK_ROOT").is_some()
    {
        eprintln!("skipping local.properties test: ANDROID_HOME/ANDROID_SDK_ROOT set in environment");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("app");
    copy_dir(&fixture("rn-expo-app"), &workspace);
    let sdk = fixture("fake-toolchain/fake-sdk").canonicalize().unwrap();
    fs::write(
        workspace.join("local.properties"),
        format!("sdk.dir={}\n", sdk.display()),
    )
    .unwrap();
    let toolchain = resolve_toolchain(
        &workspace,
        &ToolchainOverrides {
            android_sdk: None,
            jdk_home: Some(fixture("fake-toolchain/fake-jdk")),
            ..ToolchainOverrides::default()
        },
    )
    .unwrap();
    assert_eq!(toolchain.android_sdk, sdk);
}

#[test]
fn plans_gradle_tasks_for_artifacts_and_variants() {
    let workspace = fixture("rn-expo-app");
    let project = detect_rn_expo(&workspace, None).unwrap();
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();

    let apk = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    assert_eq!(apk.task, "assembleRelease");
    assert_eq!(apk.args, vec!["assembleRelease", "--console=plain", "--no-daemon"]);
    assert_eq!(apk.program, project.gradlew);
    assert_eq!(apk.cwd, project.android_dir);
    assert_eq!(apk.variant, "release");
    assert_eq!(apk.flavor, None);
    assert_eq!(apk.artifact, "apk");
    assert_eq!(apk.expected_extension, "apk");
    assert_eq!(
        apk.output_dir,
        project.android_dir.join("app/build/outputs/apk/release")
    );
    assert_eq!(
        apk.fingerprint,
        "rn-expo:1:expo:com.hope.fixture:release:-:apk"
    );
    let env = apk.environment();
    assert!(env.iter().any(|(k, v)| k == "ANDROID_HOME" && v == &toolchain.android_sdk.display().to_string()));
    assert!(env.iter().any(|(k, _)| k == "JAVA_HOME"));

    let aab = plan_build(
        &project,
        &PlanRequest {
            artifact: "aab".into(),
            variant: Some("release".into()),
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    assert_eq!(aab.task, "bundleRelease");
    assert_eq!(
        aab.output_dir,
        project.android_dir.join("app/build/outputs/bundle/release")
    );

    let debug_aab = plan_build(
        &project,
        &PlanRequest {
            artifact: "aab".into(),
            variant: Some("Debug".into()),
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    assert_eq!(debug_aab.task, "bundleDebug");
    assert_eq!(debug_aab.variant, "debug");

    // Unsupported selections fail explicitly.
    let bad_variant = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: Some("staging".into()),
            flavor: None,
        },
        &toolchain,
    )
    .unwrap_err();
    assert_eq!(bad_variant.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(bad_variant.to_string().contains("unsupported variant"), "{bad_variant}");

    let bad_flavor = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: Some("free".into()),
        },
        &toolchain,
    )
    .unwrap_err();
    assert_eq!(bad_flavor.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(bad_flavor.to_string().contains("no product flavors"), "{bad_flavor}");

    let bad_artifact = plan_build(
        &project,
        &PlanRequest {
            artifact: "zip".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap_err();
    assert_eq!(bad_artifact.code(), "HOPE_UNSUPPORTED_PROJECT");
}

#[test]
fn flavored_projects_require_explicit_flavor_selection() {
    let workspace = fixture("rn-expo-flavored");
    let project = detect_rn_expo(&workspace, None).unwrap();
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();

    let missing = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap_err();
    assert_eq!(missing.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(missing.to_string().contains("product flavors"), "{missing}");

    let free = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: Some("release".into()),
            flavor: Some("free".into()),
        },
        &toolchain,
    )
    .unwrap();
    assert_eq!(free.task, "assembleFreeRelease");
    assert_eq!(free.flavor.as_deref(), Some("free"));
    assert_eq!(
        free.output_dir,
        project
            .android_dir
            .join("app/build/outputs/apk/free/release")
    );
    assert_eq!(free.abis, vec!["arm64-v8a", "armeabi-v7a"]);

    let paid_bundle = plan_build(
        &project,
        &PlanRequest {
            artifact: "aab".into(),
            variant: Some("debug".into()),
            flavor: Some("paid".into()),
        },
        &toolchain,
    )
    .unwrap();
    assert_eq!(paid_bundle.task, "bundlePaidDebug");
    assert_eq!(
        paid_bundle.output_dir,
        project
            .android_dir
            .join("app/build/outputs/bundle/paid/debug")
    );

    let unknown_flavor = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: Some("enterprise".into()),
        },
        &toolchain,
    )
    .unwrap_err();
    assert_eq!(unknown_flavor.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(unknown_flavor.to_string().contains("unsupported flavor"), "{unknown_flavor}");
}

#[test]
fn fixture_gradlew_produces_discoverable_apk_and_aab_without_sdk() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("app");
    copy_dir(&fixture("rn-expo-app"), &workspace);
    let project = detect_rn_expo(&workspace, None).unwrap();
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();

    let plan = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    // Keep the fake toolchain env minimal; the fake gradlew does not need a JDK,
    // but the env passed by the adapter is exactly what the coordinator passes.
    assert!(snapshot_outputs(&plan).is_empty());
    let status = Command::new(&plan.program)
        .args(&plan.args)
        .current_dir(&plan.cwd)
        .env("JAVA_HOME", &toolchain.java_home.clone().unwrap())
        .status()
        .unwrap();
    assert!(status.success());
    let found = discover_artifacts(&plan, &[]);
    assert_eq!(
        found,
        vec![project
            .android_dir
            .join("app/build/outputs/apk/release/app-release.apk")]
    );
    let content = fs::read_to_string(&found[0]).unwrap();
    assert!(content.starts_with("PK-VALID-APK"), "content: {content}");

    // AAB plan + execution discovers the bundle artifact.
    let aab_plan = plan_build(
        &project,
        &PlanRequest {
            artifact: "aab".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    assert!(snapshot_outputs(&aab_plan).is_empty());
    let status = Command::new(&aab_plan.program)
        .args(&aab_plan.args)
        .current_dir(&aab_plan.cwd)
        .status()
        .unwrap();
    assert!(status.success());
    let found = discover_artifacts(&aab_plan, &[]);
    assert_eq!(
        found,
        vec![project
            .android_dir
            .join("app/build/outputs/bundle/release/app-release.aab")]
    );
    assert!(fs::read_to_string(&found[0]).unwrap().starts_with("AAB-VERIFIED"));
}

#[test]
fn discovery_ignores_stale_outputs_and_returns_sorted_split_apks() {
    let workspace = fixture("rn-expo-app");
    let project = detect_rn_expo(&workspace, None).unwrap();
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();
    let plan = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut plan = plan;
    plan.output_dir = tmp.path().join("outputs/apk/release");
    fs::create_dir_all(&plan.output_dir).unwrap();
    // Existing artifact from a previous build: snapshot before, must not be
    // reported as produced by this build.
    let stale = plan.output_dir.join("app-release.apk");
    fs::write(&stale, "PK-VALID-APK stale\n").unwrap();
    let before = snapshot_outputs(&plan);
    assert_eq!(before.len(), 1);
    assert!(discover_artifacts(&plan, &before).is_empty());

    // Split APKs produced by this build are all discovered in sorted order.
    fs::write(plan.output_dir.join("app-arm64-v8a-release.apk"), "PK-VALID-APK 1\n").unwrap();
    fs::write(plan.output_dir.join("app-armeabi-v7a-release.apk"), "PK-VALID-APK 2\n").unwrap();
    fs::write(plan.output_dir.join("notes.txt"), "ignore me\n").unwrap();
    let found = discover_artifacts(&plan, &before);
    assert_eq!(
        found,
        vec![
            plan.output_dir.join("app-arm64-v8a-release.apk"),
            plan.output_dir.join("app-armeabi-v7a-release.apk"),
        ]
    );
}
