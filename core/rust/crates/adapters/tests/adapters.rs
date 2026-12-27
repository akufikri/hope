//! RN/Expo adapter tests: read-only detection, flavors/ABIs, toolchain
//! resolution, Gradle task planning and artifact discovery against fixtures/.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use hope_adapters::{
    detect_flutter, detect_kotlin, detect_project, detect_rn_expo, discover_artifacts, plan_build,
    resolve_toolchain, snapshot_outputs, AdapterError, PlanRequest, ResolvedToolchain,
    ToolchainOverrides,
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
        flutter: Some(fixture("fake-toolchain/fake-flutter")),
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


// ---- P1 adapters: Flutter and Kotlin ----

#[test]
fn detect_project_dispatches_rn_flutter_and_kotlin_read_only() {
    for (name, adapter, framework) in [
        ("rn-expo-app", "rn-expo", "expo"),
        ("flutter-app", "flutter", "flutter"),
        ("kotlin-app", "kotlin", "kotlin"),
    ] {
        let workspace = fixture(name);
        let before = tree_snapshot(&workspace);
        let project = detect_project(&workspace, None).unwrap();
        assert_eq!(project.adapter, adapter, "{name}");
        assert_eq!(project.framework, framework, "{name}");
        let after = tree_snapshot(&workspace);
        assert_eq!(before, after, "detect_project must not mutate {name}");
    }

    let flutter = detect_project(&fixture("flutter-app"), None).unwrap();
    assert_eq!(flutter.package_name.as_deref(), Some("hope_flutter_app"));
    assert_eq!(flutter.application_id.as_deref(), Some("com.hope.flutter"));
    assert_eq!(flutter.gradlew, flutter.android_dir.join("gradlew"));

    let kotlin = detect_project(&fixture("kotlin-app"), None).unwrap();
    assert_eq!(kotlin.package_name.as_deref(), Some("hope-kotlin-app"));
    assert_eq!(kotlin.application_id.as_deref(), Some("com.hope.kotlin"));
    assert_eq!(kotlin.android_dir, fixture("kotlin-app").canonicalize().unwrap());
    assert_eq!(kotlin.gradlew, kotlin.android_dir.join("gradlew"));

    // Explicit framework selection disambiguates mixed markers.
    let mixed = tempfile::tempdir().unwrap();
    copy_dir(&fixture("flutter-app"), mixed.path());
    fs::write(
        mixed.path().join("package.json"),
        r#"{"name":"mixed","dependencies":{"react-native":"0.73.0"}}"#,
    )
    .unwrap();
    let err = detect_project(mixed.path(), None).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("ambiguous"), "{err}");
    assert!(err.to_string().contains("explicit"), "{err}");
    assert_eq!(
        detect_project(mixed.path(), Some("flutter")).unwrap().adapter,
        "flutter"
    );
    assert_eq!(
        detect_project(mixed.path(), Some("react-native")).unwrap().adapter,
        "rn-expo"
    );

    // Explicit selection of the wrong framework fails clearly.
    let err = detect_project(&fixture("flutter-app"), Some("kotlin")).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    let err = detect_project(&fixture("rn-expo-app"), Some("flutter")).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    let err = detect_project(&fixture("kotlin-app"), Some("expo")).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    let err = detect_project(&fixture("rn-expo-app"), Some("bogus")).unwrap_err();
    assert!(err.to_string().contains("unsupported framework"), "{err}");

    // Unsupported project (empty dir) explains supported layouts.
    let empty = tempfile::tempdir().unwrap();
    let err = detect_project(empty.path(), None).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("Flutter"), "{err}");
    assert!(err.to_string().contains("Kotlin"), "{err}");
}

#[test]
fn rejects_invalid_flutter_and_kotlin_projects() {
    // pubspec without flutter dependency.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("pubspec.yaml"), "name: plain_dart\n").unwrap();
    let err = detect_flutter(tmp.path()).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("flutter SDK dependency"), "{err}");

    // Flutter without generated android/ project.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("pubspec.yaml"),
        "name: app\ndependencies:\n  flutter:\n    sdk: flutter\n",
    )
    .unwrap();
    let err = detect_flutter(tmp.path()).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("android/"), "{err}");

    // Kotlin Gradle project missing the Kotlin Android plugin/sources.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(root.join("gradlew"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"java-app\"\n").unwrap();
    fs::create_dir_all(root.join("app")).unwrap();
    fs::write(
        root.join("app/build.gradle"),
        "plugins { id(\"com.android.application\") }\nandroid {\n defaultConfig { applicationId \"com.hope.java\" }\n}\n",
    )
    .unwrap();
    let err = detect_kotlin(root).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("Kotlin Android"), "{err}");

    // Missing root gradlew.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("settings.gradle"), "").unwrap();
    fs::create_dir_all(tmp.path().join("app")).unwrap();
    fs::write(tmp.path().join("app/build.gradle"), "").unwrap();
    let err = detect_kotlin(tmp.path()).unwrap_err();
    assert_eq!(err.code(), "HOPE_UNSUPPORTED_PROJECT");
    assert!(err.to_string().contains("gradlew"), "{err}");
}

#[test]
fn plans_and_executes_flutter_fixture_read_only_then_builds() {
    let workspace = fixture("flutter-app");
    let project = detect_flutter(&workspace).unwrap();
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();
    assert_eq!(
        toolchain.flutter,
        Some(fixture("fake-toolchain/fake-flutter"))
    );

    let before = tree_snapshot(&workspace);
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
    assert_eq!(apk.adapter, "flutter");
    assert_eq!(apk.framework, "flutter");
    assert_eq!(apk.program, fixture("fake-toolchain/fake-flutter"));
    assert_eq!(
        apk.args,
        vec!["build", "apk", "--release", "--no-pub"]
    );
    assert_eq!(apk.cwd, workspace.canonicalize().unwrap());
    assert_eq!(apk.task, "flutter build apk --release --no-pub");
    assert_eq!(apk.variant, "release");
    assert_eq!(apk.flavor, None);
    assert_eq!(apk.artifact, "apk");
    assert_eq!(apk.expected_extension, "apk");
    assert_eq!(
        apk.output_dir,
        workspace.canonicalize().unwrap().join("build/app/outputs/flutter-apk")
    );
    assert_eq!(apk.fingerprint, "flutter:1:flutter:com.hope.flutter:release:-:apk");
    let env = apk.environment();
    assert!(env.iter().any(|(k, _)| k == "ANDROID_HOME"));
    assert!(env.iter().any(|(k, _)| k == "JAVA_HOME"));
    assert_eq!(before, tree_snapshot(&workspace), "Flutter planning must be read-only");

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
    assert_eq!(aab.args, vec!["build", "appbundle", "--release", "--no-pub"]);
    assert_eq!(
        aab.output_dir,
        workspace.canonicalize().unwrap().join("build/app/outputs/bundle")
    );
    assert_eq!(aab.fingerprint, "flutter:1:flutter:com.hope.flutter:release:-:aab");

    let bad_variant = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: Some("debug".into()),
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
    assert!(bad_flavor.to_string().contains("no product flavors"), "{bad_flavor}");

    // Execute against a temporary copy; fake-flutter writes discoverable artifacts.
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("app");
    copy_dir(&workspace, &ws);
    let project = detect_flutter(&ws).unwrap();
    let toolchain = resolve_toolchain(&ws, &fixture_overrides()).unwrap();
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
    assert!(snapshot_outputs(&apk).is_empty());
    let status = Command::new(&apk.program).args(&apk.args).current_dir(&apk.cwd).status().unwrap();
    assert!(status.success());
    let found = discover_artifacts(&apk, &[]);
    assert_eq!(
        found,
        vec![ws.canonicalize().unwrap().join("build/app/outputs/flutter-apk/app-release.apk")]
    );
    assert!(fs::read_to_string(&found[0]).unwrap().starts_with("PK-VALID-APK"));

    let aab = plan_build(
        &project,
        &PlanRequest {
            artifact: "aab".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    let status = Command::new(&aab.program).args(&aab.args).current_dir(&aab.cwd).status().unwrap();
    assert!(status.success());
    let found = discover_artifacts(&aab, &[]);
    assert_eq!(
        found,
        vec![ws.canonicalize().unwrap().join("build/app/outputs/bundle/release/app-release.aab")]
    );
    assert!(fs::read_to_string(&found[0]).unwrap().starts_with("AAB-VERIFIED"));
}

#[test]
fn flutter_flavor_planning_and_toolchain_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("flavor-app");
    copy_dir(&fixture("flutter-app"), &ws);
    let gradle = ws.join("android/app/build.gradle");
    let original = fs::read_to_string(&gradle).unwrap();
    let flavored = original.replace(
        "    buildTypes {",
        "    productFlavors {\n        free {\n        }\n        paid {\n        }\n    }\n    buildTypes {",
    );
    fs::write(&gradle, flavored).unwrap();

    let project = detect_flutter(&ws).unwrap();
    assert_eq!(project.flavors, vec!["free".to_string(), "paid".to_string()]);
    let toolchain = resolve_toolchain(&ws, &fixture_overrides()).unwrap();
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
    assert!(missing.to_string().contains("product flavors"), "{missing}");

    let free = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: Some("free".into()),
        },
        &toolchain,
    )
    .unwrap();
    assert_eq!(free.flavor.as_deref(), Some("free"));
    assert_eq!(
        free.args,
        vec!["build", "apk", "--release", "--no-pub", "--flavor", "free"]
    );
    assert!(free.task.contains("--flavor free"), "{}", free.task);
    let status = Command::new(&free.program).args(&free.args).current_dir(&free.cwd).status().unwrap();
    assert!(status.success());
    let found = discover_artifacts(&free, &[]);
    assert_eq!(
        found,
        vec![ws.canonicalize().unwrap().join("build/app/outputs/flutter-apk/app-free-release.apk")]
    );

    let paid_aab = plan_build(
        &project,
        &PlanRequest {
            artifact: "aab".into(),
            variant: None,
            flavor: Some("paid".into()),
        },
        &toolchain,
    )
    .unwrap();
    let status = Command::new(&paid_aab.program).args(&paid_aab.args).current_dir(&paid_aab.cwd).status().unwrap();
    assert!(status.success());
    let found = discover_artifacts(&paid_aab, &[]);
    assert_eq!(
        found,
        vec![ws.canonicalize().unwrap().join("build/app/outputs/bundle/release/app-paid-release.aab")]
    );

    let unknown = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: Some("enterprise".into()),
        },
        &toolchain,
    )
    .unwrap_err();
    assert!(unknown.to_string().contains("unsupported flavor"), "{unknown}");

    // Explicit missing --flutter override and missing resolved flutter binary.
    let err = resolve_toolchain(
        &ws,
        &ToolchainOverrides {
            flutter: Some(tmp.path().join("missing-flutter")),
            ..fixture_overrides()
        },
    )
    .unwrap_err();
    assert_eq!(err.code(), "HOPE_TOOLCHAIN_MISSING");
    assert!(err.to_string().contains("--flutter"), "{err}");

    let mut no_flutter: ResolvedToolchain = toolchain.clone();
    no_flutter.flutter = None;
    let err = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: Some("free".into()),
        },
        &no_flutter,
    )
    .unwrap_err();
    assert_eq!(err.code(), "HOPE_TOOLCHAIN_MISSING");
    assert!(err.to_string().contains("Flutter SDK executable not found"), "{err}");
}

#[test]
fn plans_and_executes_kotlin_fixture_and_flavors() {
    let workspace = fixture("kotlin-app");
    let project = detect_kotlin(&workspace).unwrap();
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();
    assert_eq!(toolchain.gradlew, workspace.canonicalize().unwrap().join("gradlew"));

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
    assert_eq!(apk.adapter, "kotlin");
    assert_eq!(apk.framework, "kotlin");
    assert_eq!(apk.program, workspace.canonicalize().unwrap().join("gradlew"));
    assert_eq!(apk.args, vec!["assembleRelease", "--console=plain", "--no-daemon"]);
    assert_eq!(apk.cwd, workspace.canonicalize().unwrap());
    assert_eq!(apk.task, "assembleRelease");
    assert_eq!(apk.variant, "release");
    assert_eq!(
        apk.output_dir,
        workspace.canonicalize().unwrap().join("app/build/outputs/apk/release")
    );
    assert_eq!(apk.fingerprint, "kotlin:1:kotlin:com.hope.kotlin:release:-:apk");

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
    assert_eq!(
        debug_aab.output_dir,
        workspace.canonicalize().unwrap().join("app/build/outputs/bundle/debug")
    );

    // Temporary copy: execute fake Gradle wrapper and discover artifacts.
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("kotlin-app");
    copy_dir(&workspace, &ws);
    let project = detect_kotlin(&ws).unwrap();
    let toolchain = resolve_toolchain(&ws, &fixture_overrides()).unwrap();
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
    assert!(snapshot_outputs(&apk).is_empty());
    let status = Command::new(&apk.program).args(&apk.args).current_dir(&apk.cwd).status().unwrap();
    assert!(status.success());
    let found = discover_artifacts(&apk, &[]);
    assert_eq!(found, vec![ws.canonicalize().unwrap().join("app/build/outputs/apk/release/app-release.apk")]);
    assert!(fs::read_to_string(&found[0]).unwrap().starts_with("PK-VALID-APK"));

    let aab = plan_build(
        &project,
        &PlanRequest {
            artifact: "aab".into(),
            variant: None,
            flavor: None,
        },
        &toolchain,
    )
    .unwrap();
    let status = Command::new(&aab.program).args(&aab.args).current_dir(&aab.cwd).status().unwrap();
    assert!(status.success());
    let found = discover_artifacts(&aab, &[]);
    assert_eq!(found, vec![ws.canonicalize().unwrap().join("app/build/outputs/bundle/release/app-release.aab")]);
    assert!(fs::read_to_string(&found[0]).unwrap().starts_with("AAB-VERIFIED"));

    // Add product flavors to a temp copy and verify flavor task/path rules.
    let gradle_path = ws.join("app/build.gradle.kts");
    let original = fs::read_to_string(&gradle_path).unwrap();
    let flavored = original.replace(
        "    buildTypes {",
        "    productFlavors {\n        create(\"free\") {\n        }\n        create(\"paid\") {\n        }\n    }\n    buildTypes {",
    );
    fs::write(&gradle_path, flavored).unwrap();
    let project = detect_kotlin(&ws).unwrap();
    assert_eq!(project.flavors, vec!["free".to_string(), "paid".to_string()]);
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
    assert!(missing.to_string().contains("product flavors"), "{missing}");
    let free = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: Some("free".into()),
        },
        &toolchain,
    )
    .unwrap();
    assert_eq!(free.task, "assembleFreeRelease");
    assert_eq!(
        free.output_dir,
        ws.canonicalize().unwrap().join("app/build/outputs/apk/free/release")
    );
    let status = Command::new(&free.program).args(&free.args).current_dir(&free.cwd).status().unwrap();
    assert!(status.success());
    let found = discover_artifacts(&free, &[]);
    assert_eq!(found, vec![ws.canonicalize().unwrap().join("app/build/outputs/apk/free/release/app-free-release.apk")]);
    let paid = plan_build(
        &project,
        &PlanRequest {
            artifact: "aab".into(),
            variant: Some("release".into()),
            flavor: Some("paid".into()),
        },
        &toolchain,
    )
    .unwrap();
    assert_eq!(paid.task, "bundlePaidRelease");
    let unknown = plan_build(
        &project,
        &PlanRequest {
            artifact: "apk".into(),
            variant: None,
            flavor: Some("enterprise".into()),
        },
        &toolchain,
    )
    .unwrap_err();
    assert!(unknown.to_string().contains("unsupported flavor"), "{unknown}");
}

#[test]
fn applies_tuned_gradle_policy_and_generalized_profile_key() {
    use hope_adapters::{apply_gradle_tuning, GradleTuning};
    let workspace = fixture("rn-expo-app");
    let before = tree_snapshot(&workspace);
    let project = detect_rn_expo(&workspace, None).unwrap();
    let toolchain = resolve_toolchain(&workspace, &fixture_overrides()).unwrap();
    let mut plan = plan_build(
        &project,
        &PlanRequest { artifact: "apk".into(), variant: None, flavor: None },
        &toolchain,
    )
    .unwrap();
    let base_fingerprint = plan.fingerprint.clone();
    let tuning = GradleTuning::default();
    assert!(apply_gradle_tuning(&mut plan, &tuning));
    assert!(plan.args.contains(&"--build-cache".to_string()));
    assert!(plan.args.contains(&"--parallel".to_string()));
    assert!(plan.args.contains(&"--max-workers=2".to_string()));
    let env = plan.environment();
    assert!(env.iter().any(|(k, v)| k == "GRADLE_OPTS" && v == "-Xmx768m -Dorg.gradle.workers.max=2"));
    assert_eq!(plan.fingerprint, format!("{base_fingerprint}:gradle:tuned:p1:bc1:w2:xmx768"));
    let key = plan.resource_profile_key();
    assert_eq!(key, "profile:rn-expo:1:expo:assembleRelease:apk:tuned:p1:bc1:w2:xmx768");
    assert!(!key.contains("com.hope.realrn"));
    // Idempotent application does not duplicate flags.
    let args_before = plan.args.clone();
    let fingerprint_before = plan.fingerprint.clone();
    assert!(apply_gradle_tuning(&mut plan, &tuning));
    assert_eq!(plan.args, args_before);
    assert_eq!(plan.fingerprint, fingerprint_before);

    // Disabled policy leaves a fresh plan untouched (no project mutation).
    let mut off_plan = plan_build(
        &project,
        &PlanRequest { artifact: "apk".into(), variant: None, flavor: None },
        &toolchain,
    )
    .unwrap();
    let off_before = off_plan.args.clone();
    let mut off = tuning.clone();
    off.enabled = false;
    assert!(!apply_gradle_tuning(&mut off_plan, &off));
    assert_eq!(off_plan.args, off_before);
    assert_eq!(off_plan.resource_profile_key(), "profile:rn-expo:1:expo:assembleRelease:apk:off");
    assert_eq!(before, tree_snapshot(&workspace));
}

#[test]
fn tuning_validation_rejects_out_of_range_workers_and_heap() {
    use hope_adapters::GradleTuning;
    let mut t = GradleTuning::default();
    assert!(t.validate().is_ok());
    t.max_workers = 0;
    assert!(t.validate().is_err());
    t.max_workers = 65;
    assert!(t.validate().is_err());
    t.max_workers = 2;
    t.jvm_xmx_mib = 128;
    assert!(t.validate().is_err());
    t.jvm_xmx_mib = 9000;
    assert!(t.validate().is_err());
}
