//! `hope-admin` — companion CLI for P1/P2 Hope commands.
//!
//! Invoked by the Blood `hope` CLI for extended/admin command groups. Read-only
//! state inspection uses SQLite read-only connections; mutations go through the
//! coordinator over IPC so the coordinator remains the single state writer.
//! Local registry/config files are private JSON under the Hope home.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use hope_ipc::{Client, ClientError, RpcError};

const EXIT_USAGE: u8 = 2;
const EXIT_ENV: u8 = 3;
const EXIT_BUILD: u8 = 4;
const EXIT_VERIFY: u8 = 5;
const EXIT_CANCEL: u8 = 6;
const EXIT_COORDINATOR: u8 = 7;

struct AdminErr {
    code: u8,
    message: String,
}

impl AdminErr {
    fn usage(msg: impl Into<String>) -> Self {
        AdminErr { code: EXIT_USAGE, message: msg.into() }
    }
    fn env(msg: impl Into<String>) -> Self {
        AdminErr { code: EXIT_ENV, message: msg.into() }
    }
    fn coord(msg: impl Into<String>) -> Self {
        AdminErr { code: EXIT_COORDINATOR, message: msg.into() }
    }
}

impl From<std::io::Error> for AdminErr {
    fn from(e: std::io::Error) -> Self {
        AdminErr::env(format!("I/O error: {e}"))
    }
}

impl From<rusqlite::Error> for AdminErr {
    fn from(e: rusqlite::Error) -> Self {
        AdminErr::env(format!("state database error: {e}"))
    }
}

type AdminResult<T> = Result<T, AdminErr>;

enum Output {
    Json(Value),
    Text(String),
    JsonCode(Value, u8),
}

struct Ctx {
    home: PathBuf,
    socket: PathBuf,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_home() -> Result<PathBuf, AdminErr> {
    if let Some(h) = std::env::var_os("HOPE_HOME") {
        if !h.is_empty() {
            return Ok(PathBuf::from(h));
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| AdminErr::env("HOME is not set; pass --home DIR"))?;
    Ok(PathBuf::from(home).join(".hope"))
}

impl Ctx {
    fn parse(args: Vec<String>) -> AdminResult<(Ctx, Vec<String>)> {
        let mut home: Option<PathBuf> = None;
        let mut socket: Option<PathBuf> = None;
        let mut i = 0usize;
        while i < args.len() {
            match args[i].as_str() {
                "--home" => {
                    i += 1;
                    let v = args.get(i).ok_or_else(|| AdminErr::usage("missing value for --home"))?;
                    home = Some(PathBuf::from(v));
                    i += 1;
                }
                "--socket" => {
                    i += 1;
                    let v = args.get(i).ok_or_else(|| AdminErr::usage("missing value for --socket"))?;
                    socket = Some(PathBuf::from(v));
                    i += 1;
                }
                _ => break,
            }
        }
        let home = match home {
            Some(h) => h,
            None => default_home()?,
        };
        let home = std::path::absolute(&home).map_err(|e| AdminErr::env(format!("cannot resolve home: {e}")))?;
        let socket = socket.unwrap_or_else(|| home.join("run").join("coordinator.sock"));
        Ok((Ctx { home, socket }, args[i..].to_vec()))
    }

    fn connect(&self) -> AdminResult<Client> {
        Client::connect_hello(&self.socket).map_err(|e| {
            AdminErr::coord(format!("coordinator is not reachable at {}: {e}", self.socket.display()))
        })
    }

    fn rpc(&self, method: &str, params: Value) -> AdminResult<Value> {
        let mut client = self.connect()?;
        client
            .request(method, params)
            .map_err(|e| map_client_error(e))
    }

    fn db(&self) -> AdminResult<Option<Connection>> {
        let path = self.home.join("state").join("journal.db");
        if !path.is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(Some(conn))
    }

    fn config_path(&self) -> PathBuf {
        self.home.join("config.json")
    }
    fn projects_path(&self) -> PathBuf {
        self.home.join("projects.json")
    }
}

fn map_rpc(r: RpcError) -> AdminErr {
    let code = match r.code.as_str() {
        "HOPE_REQUEST_INVALID" | "HOPE_UNSUPPORTED_PROJECT" | "HOPE_UNSUPPORTED_VARIANT" => EXIT_USAGE,
        "HOPE_TOOLCHAIN_MISSING" => EXIT_ENV,
        "HOPE_VERIFY_FAILED" => EXIT_VERIFY,
        _ => EXIT_COORDINATOR,
    };
    AdminErr { code, message: format!("{}: {}", r.code, r.message) }
}

fn map_client_error(e: ClientError) -> AdminErr {
    match e {
        ClientError::Rpc(r) => map_rpc(r),
        other => AdminErr::coord(other.to_string()),
    }
}

fn print_output(out: Output) -> AdminResult<u8> {
    match out {
        Output::Json(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| "null".into()));
            Ok(0)
        }
        Output::Text(t) => {
            if t.ends_with('\n') {
                print!("{t}");
            } else {
                println!("{t}");
            }
            Ok(0)
        }
        Output::JsonCode(v, code) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| "null".into()));
            Ok(code)
        }
    }
}

fn ensure_private_dir(path: &Path) -> AdminResult<()> {
    fs::create_dir_all(path)?;
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(AdminErr::env(format!("{} is not a real directory", path.display())));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write_private_atomic(path: &Path, data: &[u8]) -> AdminResult<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

fn load_json_object(path: &Path, default: Value) -> AdminResult<Value> {
    if !path.is_file() {
        return Ok(default);
    }
    let text = fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| AdminErr::env(format!("{} is not valid JSON: {e}", path.display())))?;
    if !value.is_object() {
        return Err(AdminErr::env(format!("{} must contain a JSON object", path.display())));
    }
    Ok(value)
}

fn write_json_private(path: &Path, value: &Value) -> AdminResult<()> {
    let mut data = serde_json::to_vec_pretty(value)
        .map_err(|e| AdminErr::env(format!("cannot encode JSON: {e}")))?;
    data.push(b'\n');
    write_private_atomic(path, &data)
}

fn parse_json_or_string(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

fn optional_value_arg(args: &[String], flag: &str) -> AdminResult<Option<String>> {
    let mut found = None;
    let mut i = 0usize;
    while i < args.len() {
        if args[i] == flag {
            i += 1;
            let v = args.get(i).ok_or_else(|| AdminErr::usage(format!("missing value for {flag}")))?;
            found = Some(v.clone());
            i += 1;
        } else if let Some(rest) = args[i].strip_prefix(&format!("{flag}=")) {
            found = Some(rest.to_string());
            i += 1;
        } else {
            i += 1;
        }
    }
    Ok(found)
}

fn flag_present(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}


fn parse_u64_arg(raw: &str, flag: &str) -> AdminResult<u64> {
    raw.parse::<u64>()
        .map_err(|_| AdminErr::usage(format!("{flag} must be a non-negative integer")))
}

fn default_config() -> Value {
    json!({
        "project": {"framework": "auto"},
        "build": {"target": "apk", "variant": "release", "priority": "normal", "execution": "gradle"},
        "governor": {"mode": "balanced", "max_memory": "auto", "max_workers": "auto", "safety_reserve": "1GiB", "thermal_aware": true},
        "scheduler": {"policy": "adaptive", "fairness": true, "starvation_prevention": true},
        "daemon": {"idle_timeout": "60s", "recovery_enabled": true},
        "cache": {"enabled": true, "max_size": "10GiB", "compression": "zstd"},
        "telemetry": {"enabled": false},
        "appearance": {"theme": "dark"},
        "toolchain": {}
    })
}

fn config_key_parts(key: &str) -> AdminResult<Vec<String>> {
    if key.is_empty() || key.len() > 128 {
        return Err(AdminErr::usage("config key must be 1..=128 bytes"));
    }
    let parts: Vec<String> = key.split('.').map(str::to_string).collect();
    for part in &parts {
        if part.is_empty()
            || !part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(AdminErr::usage(format!("invalid config key segment {part:?}")));
        }
        let lower = part.to_ascii_lowercase();
        for banned in ["password", "passwd", "secret", "token", "keystore", "keypass", "private-key", "api-key"] {
            if lower.contains(banned) {
                return Err(AdminErr::usage(format!(
                    "config key {key:?} looks secret-bearing; secrets are never stored in config"
                )));
            }
        }
    }
    let allowed_roots = [
        "project", "build", "governor", "scheduler", "daemon", "cache", "telemetry", "appearance", "toolchain",
    ];
    if !allowed_roots.contains(&parts[0].as_str()) {
        return Err(AdminErr::usage(format!(
            "unknown config section {:?}; allowed: {}",
            parts[0],
            allowed_roots.join(", ")
        )));
    }
    Ok(parts)
}

fn get_dotted<'a>(root: &'a Value, parts: &[String]) -> Option<&'a Value> {
    let mut cur = root;
    for part in parts {
        cur = cur.as_object()?.get(part)?;
    }
    Some(cur)
}

fn set_dotted(root: &mut Value, parts: &[String], value: Value) -> AdminResult<()> {
    if parts.is_empty() {
        return Err(AdminErr::usage("empty config key"));
    }
    let mut cur = root;
    for (idx, part) in parts.iter().enumerate() {
        if !cur.is_object() {
            *cur = json!({});
        }
        let obj = cur.as_object_mut().unwrap();
        if idx == parts.len() - 1 {
            obj.insert(part.clone(), value);
            return Ok(());
        }
        cur = obj.entry(part.clone()).or_insert_with(|| json!({}));
    }
    Ok(())
}

fn unset_dotted(root: &mut Value, parts: &[String]) -> AdminResult<bool> {
    if parts.is_empty() {
        return Err(AdminErr::usage("empty config key"));
    }
    let mut cur = root;
    for (idx, part) in parts.iter().enumerate() {
        let Some(obj) = cur.as_object_mut() else {
            return Ok(false);
        };
        if idx == parts.len() - 1 {
            return Ok(obj.remove(part).is_some());
        }
        let Some(next) = obj.get_mut(part) else {
            return Ok(false);
        };
        cur = next;
    }
    Ok(false)
}

fn validate_config_value(value: &Value) -> AdminResult<()> {
    let obj = value
        .as_object()
        .ok_or_else(|| AdminErr::usage("config must be a JSON object"))?;
    let allowed_roots = [
        "project", "build", "governor", "scheduler", "daemon", "cache", "telemetry", "appearance", "toolchain",
    ];
    for (key, section) in obj {
        if !allowed_roots.contains(&key.as_str()) {
            return Err(AdminErr::usage(format!("unknown config section {key:?}")));
        }
        if !section.is_object() {
            return Err(AdminErr::usage(format!("config section {key:?} must be an object")));
        }
        let mut stack: Vec<(String, &Value)> = section
            .as_object()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v)).collect())
            .unwrap_or_default();
        while let Some((k, v)) = stack.pop() {
            let lower = k.to_ascii_lowercase();
            for banned in ["password", "passwd", "secret", "token", "keystore", "keypass", "private-key", "api-key"] {
                if lower.contains(banned) {
                    return Err(AdminErr::usage(format!(
                        "config key {key}.{k} looks secret-bearing; secrets are never stored in config"
                    )));
                }
            }
            if let Some(children) = v.as_object() {
                for (ck, cv) in children {
                    stack.push((format!("{k}.{ck}"), cv));
                }
            }
        }
    }
    if let Some(theme) = get_dotted(value, &["appearance".into(), "theme".into()]) {
        if !matches!(theme.as_str(), Some("dark") | Some("light")) {
            return Err(AdminErr::usage("appearance.theme must be \"dark\" or \"light\""));
        }
    }
    if let Some(enabled) = get_dotted(value, &["telemetry".into(), "enabled".into()]) {
        if !enabled.is_boolean() {
            return Err(AdminErr::usage("telemetry.enabled must be a boolean"));
        }
    }
    Ok(())
}

fn cmd_config(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("config requires a subcommand: show|get|set|unset|validate|path|reset|export|import"))?;
    let rest = &args[1..];
    let path = ctx.config_path();
    match sub {
        "show" => {
            let cfg = load_json_object(&path, default_config())?;
            validate_config_value(&cfg)?;
            Ok(Output::Json(cfg))
        }
        "get" => {
            let key = rest.first().ok_or_else(|| AdminErr::usage("config get requires KEY"))?;
            let parts = config_key_parts(key)?;
            let cfg = load_json_object(&path, default_config())?;
            let value = get_dotted(&cfg, &parts)
                .ok_or_else(|| AdminErr::usage(format!("config key {key:?} is not set")))?;
            Ok(Output::Json(json!({"key": key, "value": value})))
        }
        "set" => {
            if rest.len() < 2 {
                return Err(AdminErr::usage("config set requires KEY VALUE"));
            }
            let key = &rest[0];
            let raw = rest[1..].join(" ");
            let parts = config_key_parts(key)?;
            let mut cfg = load_json_object(&path, default_config())?;
            let value = parse_json_or_string(&raw);
            set_dotted(&mut cfg, &parts, value.clone())?;
            validate_config_value(&cfg)?;
            write_json_private(&path, &cfg)?;
            Ok(Output::Json(json!({"set": true, "key": key, "value": value, "path": path.display().to_string()})))
        }
        "unset" => {
            let key = rest.first().ok_or_else(|| AdminErr::usage("config unset requires KEY"))?;
            let parts = config_key_parts(key)?;
            let mut cfg = load_json_object(&path, default_config())?;
            let removed = unset_dotted(&mut cfg, &parts)?;
            validate_config_value(&cfg)?;
            write_json_private(&path, &cfg)?;
            Ok(Output::Json(json!({"unset": removed, "key": key, "path": path.display().to_string()})))
        }
        "validate" => {
            let cfg = load_json_object(&path, default_config())?;
            validate_config_value(&cfg)?;
            Ok(Output::Json(json!({"valid": true, "path": path.display().to_string(), "sections": cfg.as_object().map(|m| m.len()).unwrap_or(0)})))
        }
        "path" => Ok(Output::Text(path.display().to_string())),
        "reset" => {
            let cfg = default_config();
            validate_config_value(&cfg)?;
            write_json_private(&path, &cfg)?;
            Ok(Output::Json(json!({"reset": true, "path": path.display().to_string(), "config": cfg})))
        }
        "export" => {
            let dest = rest.first().ok_or_else(|| AdminErr::usage("config export requires PATH"))?;
            let cfg = load_json_object(&path, default_config())?;
            validate_config_value(&cfg)?;
            let data = serde_json::to_vec_pretty(&cfg).map_err(|e| AdminErr::env(e.to_string()))?;
            fs::write(dest, [data.as_slice(), b"\n".as_slice()].concat())?;
            Ok(Output::Json(json!({"exported": true, "output": dest, "path": path.display().to_string()})))
        }
        "import" => {
            let src = rest.first().ok_or_else(|| AdminErr::usage("config import requires PATH"))?;
            let text = fs::read_to_string(src)?;
            let cfg: Value = serde_json::from_str(&text)
                .map_err(|e| AdminErr::usage(format!("import file is not valid JSON: {e}")))?;
            validate_config_value(&cfg)?;
            write_json_private(&path, &cfg)?;
            Ok(Output::Json(json!({"imported": true, "source": src, "path": path.display().to_string()})))
        }
        other => Err(AdminErr::usage(format!("unknown config subcommand {other:?}"))),
    }
}

fn load_projects(ctx: &Ctx) -> AdminResult<Value> {
    let value = load_json_object(&ctx.projects_path(), json!({"projects": []}))?;
    if !value.get("projects").map(Value::is_array).unwrap_or(false) {
        return Err(AdminErr::env("projects.json must contain a `projects` array"));
    }
    Ok(value)
}

fn project_id_for(path: &str) -> String {
    let hex = blake3::hash(path.as_bytes()).to_hex().to_string();
    format!("p-{}", &hex[..8])
}

fn cmd_projects(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("projects requires a subcommand: list|add|remove|inspect|scan"))?;
    let rest = &args[1..];
    let mut doc = load_projects(ctx)?;
    let save = |doc: &Value| -> AdminResult<()> { write_json_private(&ctx.projects_path(), doc) };
    match sub {
        "list" => Ok(Output::Json(json!({
            "kind": "projects",
            "path": ctx.projects_path().display().to_string(),
            "projects": doc.get("projects").cloned().unwrap_or_else(|| json!([])),
        }))),
        "add" => {
            let raw = rest.first().ok_or_else(|| AdminErr::usage("projects add requires PATH"))?;
            let path = fs::canonicalize(raw).map_err(|e| AdminErr::env(format!("cannot resolve project path {raw}: {e}")))?;
            if !path.is_dir() {
                return Err(AdminErr::usage("project path must be a directory"));
            }
            let path_str = path.display().to_string();
            let id = project_id_for(&path_str);
            let mut projects = doc["projects"].as_array().cloned().unwrap_or_default();
            if let Some(existing) = projects.iter_mut().find(|p| p.get("id").and_then(Value::as_str) == Some(&id)) {
                existing["path"] = json!(path_str);
                existing["name"] = json!(path.file_name().and_then(|n| n.to_str()).unwrap_or("project"));
                let updated = existing.clone();
                doc["projects"] = Value::Array(projects);
                save(&doc)?;
                return Ok(Output::Json(json!({"added": false, "updated": true, "project": updated, "path": ctx.projects_path().display().to_string()})));
            }
            let name = fs::canonicalize(&path).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_else(|| "project".into());
            let project = json!({"id": id, "name": name, "path": path_str, "added_at_ms": now_ms()});
            projects.push(project.clone());
            doc["projects"] = Value::Array(projects);
            save(&doc)?;
            Ok(Output::Json(json!({"added": true, "project": project, "path": ctx.projects_path().display().to_string()})))
        }
        "remove" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("projects remove requires ID"))?;
            let projects = doc["projects"].as_array().cloned().unwrap_or_default();
            let before = projects.len();
            let remaining: Vec<Value> = projects.into_iter().filter(|p| p.get("id").and_then(Value::as_str) != Some(id.as_str())).collect();
            let removed = before - remaining.len();
            doc["projects"] = Value::Array(remaining);
            if removed > 0 { save(&doc)?; }
            if removed == 0 { return Err(AdminErr::usage(format!("project {id:?} is not registered"))); }
            Ok(Output::Json(json!({"removed": true, "id": id, "registration_only": true})))
        }
        "inspect" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("projects inspect requires ID"))?;
            let projects = doc["projects"].as_array().cloned().unwrap_or_default();
            let found = projects.into_iter().find(|p| p.get("id").and_then(Value::as_str) == Some(id.as_str()) || p.get("path").and_then(Value::as_str) == Some(id.as_str()))
                .ok_or_else(|| AdminErr::usage(format!("project {id:?} is not registered")))?;
            Ok(Output::Json(json!({"kind": "project", "project": found})))
        }
        "scan" => {
            let raw = rest.first().ok_or_else(|| AdminErr::usage("projects scan requires PATH"))?;
            let root = fs::canonicalize(raw).map_err(|e| AdminErr::env(format!("cannot resolve scan path {raw}: {e}")))?;
            if !root.is_dir() {
                return Err(AdminErr::usage("scan path must be a directory"));
            }
            let mut entries: Vec<PathBuf> = fs::read_dir(&root)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            entries.sort();
            let mut projects = doc["projects"].as_array().cloned().unwrap_or_default();
            let mut added = Vec::new();
            let mut skipped = Vec::new();
            for dir in entries {
                let canonical = match fs::canonicalize(&dir) { Ok(p) => p, Err(_) => continue };
                match hope_adapters::detect_project(&canonical, None) {
                    Ok(detected) => {
                        let path_str = canonical.display().to_string();
                        let id = project_id_for(&path_str);
                        if projects.iter().any(|p| p.get("id").and_then(Value::as_str) == Some(&id)) {
                            skipped.push(json!({"path": path_str, "reason": "already_registered"}));
                            continue;
                        }
                        let entry = json!({
                            "id": id,
                            "name": canonical.file_name().and_then(|n| n.to_str()).unwrap_or("project"),
                            "path": path_str,
                            "adapter": detected.adapter,
                            "framework": detected.framework,
                            "added_at_ms": now_ms(),
                        });
                        projects.push(entry.clone());
                        added.push(entry);
                    }
                    Err(err) => skipped.push(json!({"path": canonical.display().to_string(), "reason": err.to_string()})),
                }
            }
            doc["projects"] = Value::Array(projects);
            if !added.is_empty() { save(&doc)?; }
            Ok(Output::Json(json!({"scanned": root.display().to_string(), "added": added, "skipped": skipped})))
        }
        other => Err(AdminErr::usage(format!("unknown projects subcommand {other:?}"))),
    }
}

fn adapter_descriptors() -> Vec<Value> {
    vec![
        json!({
            "id": "rn-expo", "provider": "hope-adapters", "adapter_version": "1",
            "frameworks": ["expo", "react-native"], "tier": "P0", "status": "implemented",
            "description": "React Native / Expo standalone Android Gradle builds (APK/AAB) from an existing android/ project; no prebuild, dependency install or signing edits.",
            "requires": ["android/gradlew", "android/build.gradle(.kts) or settings.gradle(.kts)", "Android SDK", "JDK 17+"]
        }),
        json!({
            "id": "flutter", "provider": "hope-adapters", "adapter_version": "1",
            "frameworks": ["flutter"], "tier": "P1", "status": "implemented",
            "description": "Flutter release Android Gradle builds (APK/AAB) from an existing android/ project; no pub get or codegen mutation.",
            "requires": ["android/gradlew", "Flutter SDK", "Android SDK", "JDK 17+"]
        }),
        json!({
            "id": "kotlin", "provider": "hope-adapters", "adapter_version": "1",
            "frameworks": ["kotlin"], "tier": "P1", "status": "implemented",
            "description": "Kotlin/JVM Android Gradle release builds (APK/AAB) from a root Gradle project.",
            "requires": ["gradlew", "settings.gradle(.kts)", "Android SDK", "JDK 17+"]
        }),
    ]
}

fn normalize_adapter_name(name: &str) -> &str {
    match name.to_ascii_lowercase().as_str() {
        "expo" | "react-native" | "rn-expo" | "rn" => "rn-expo",
        "flutter" => "flutter",
        "kotlin" | "kotlin-app" | "android-kotlin" => "kotlin",
        _ => "",
    }
}

fn cmd_adapters(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("adapters requires a subcommand: list|inspect|check"))?;
    let rest = &args[1..];
    let adapters = adapter_descriptors();
    match sub {
        "list" => Ok(Output::Json(json!({"kind": "adapters", "adapters": adapters}))),
        "inspect" => {
            let raw = rest.first().ok_or_else(|| AdminErr::usage("adapters inspect requires NAME"))?;
            let id = normalize_adapter_name(raw);
            if id.is_empty() { return Err(AdminErr::usage(format!("unknown adapter {raw:?}; supported: rn-expo, flutter, kotlin"))); }
            let adapter = adapters.into_iter().find(|a| a.get("id").and_then(Value::as_str) == Some(id)).unwrap();
            Ok(Output::Json(json!({"kind": "adapter", "adapter": adapter})))
        }
        "check" => {
            let raw = rest.first().ok_or_else(|| AdminErr::usage("adapters check requires NAME"))?;
            let id = normalize_adapter_name(raw);
            if id.is_empty() { return Err(AdminErr::usage(format!("unknown adapter {raw:?}; supported: rn-expo, flutter, kotlin"))); }
            let _adapter = adapters.into_iter().find(|a| a.get("id").and_then(Value::as_str) == Some(id)).unwrap();
            let report = ctx.rpc("toolchain.report", json!({}))?;
            let (ready, reason) = match id {
                "rn-expo" | "kotlin" => (
                    report.get("android_build_ready").and_then(Value::as_bool).unwrap_or(false),
                    report.get("missing").cloned().unwrap_or_else(|| json!([])),
                ),
                "flutter" => (
                    report.get("android_build_ready").and_then(Value::as_bool).unwrap_or(false)
                        && report.get("flutter_available").and_then(Value::as_bool).unwrap_or(false),
                    report.get("missing").cloned().unwrap_or_else(|| json!([])),
                ),
                _ => (false, json!([])),
            };
            Ok(Output::Json(json!({
                "kind": "adapter_check",
                "adapter": id,
                "ready": ready,
                "missing": reason,
                "toolchain": report,
            })))
        }
        other => Err(AdminErr::usage(format!("unknown adapters subcommand {other:?}"))),
    }
}

const ALL_COMMANDS: &[&str] = &[
    "--help", "--version", "init", "doctor", "info", "status", "analyze", "plan", "build",
    "sessions", "report", "governor", "scheduler", "top", "tui", "monitor", "hardware",
    "cache", "benchmark", "profile", "toolchain", "daemon", "logs", "artifacts", "recovery",
    "config", "security", "projects", "adapters", "experimental", "completion", "update",
];

fn cmd_completion(args: &[String]) -> AdminResult<Output> {
    let shell = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("completion requires bash|zsh|fish"))?;
    let words = ALL_COMMANDS.join(" ");
    let script = match shell {
        "bash" => format!(
            "# hope bash completion\n_hope_complete() {{\n  local cur=\"${{COMP_WORDS[COMP_CWORD]}}\"\n  COMPREPLY=( $(compgen -W \"{words}\" -- \"$cur\") )\n}}\ncomplete -F _hope_complete hope\n"
        ),
        "zsh" => format!(
            "#compdef hope\n_hope() {{\n  local -a commands\n  commands=({words})\n  _describe 'command' commands\n}}\ncompdef _hope hope\n"
        ),
        "fish" => {
            let mut s = String::from("# hope fish completion\n");
            for c in ALL_COMMANDS {
                if c.starts_with('-') { continue; }
                s.push_str(&format!("complete -c hope -n '__fish_use_subcommand' -a {c}\n"));
            }
            s
        }
        other => return Err(AdminErr::usage(format!("unsupported completion shell {other:?}; use bash, zsh or fish"))),
    };
    Ok(Output::Text(script))
}

fn cmd_update() -> AdminResult<Output> {
    Ok(Output::Json(json!({
        "current_version": env!("CARGO_PKG_VERSION"),
        "channel": "git-checkout",
        "update_method": "git pull --ff-only && ./install.sh",
        "self_replace": false,
        "note": "Hope does not silently replace its own binary or download updates; rerun the repository installer for the checked-out revision."
    })))
}

fn db_required(ctx: &Ctx) -> AdminResult<Connection> {
    ctx.db()?.ok_or_else(|| AdminErr::env("state database is not initialized; start the coordinator first"))
}

fn query_sessions(conn: &Connection, state_filter: Option<&str>, limit: usize) -> AdminResult<Vec<Value>> {
    let mut out = Vec::new();
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
        let spec_text: String = r.get(7)?;
        let spec: Value = serde_json::from_str(&spec_text).unwrap_or(json!({}));
        Ok(json!({
            "id": r.get::<_, String>(0)?,
            "workspace_id": r.get::<_, String>(1)?,
            "state": r.get::<_, String>(2)?,
            "created_at": r.get::<_, i64>(3)?,
            "updated_at": r.get::<_, i64>(4)?,
            "generation": r.get::<_, i64>(5)?,
            "request_id": r.get::<_, Option<String>>(6)?,
            "spec": spec,
        }))
    };
    if let Some(state) = state_filter {
        let mut stmt = conn.prepare(
            "SELECT id, workspace_id, state, created_at, updated_at, generation, request_id, spec_json
             FROM sessions WHERE state = ?1 ORDER BY created_at DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![state, limit as i64], map_row)?;
        for row in rows { out.push(row?); }
    } else {
        let mut stmt = conn.prepare(
            "SELECT id, workspace_id, state, created_at, updated_at, generation, request_id, spec_json
             FROM sessions ORDER BY created_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![limit as i64], map_row)?;
        for row in rows { out.push(row?); }
    }
    Ok(out)
}

fn query_session_by_id(conn: &Connection, id: &str) -> AdminResult<Option<Value>> {
    let mut stmt = conn.prepare(
        "SELECT id, workspace_id, state, created_at, updated_at, generation, request_id, spec_json
         FROM sessions WHERE id = ?1",
    )?;
    let mut rows = stmt.query_map(rusqlite::params![id], |r| {
        let spec_text: String = r.get(7)?;
        let spec: Value = serde_json::from_str(&spec_text).unwrap_or(json!({}));
        Ok(json!({
            "id": r.get::<_, String>(0)?,
            "workspace_id": r.get::<_, String>(1)?,
            "state": r.get::<_, String>(2)?,
            "created_at": r.get::<_, i64>(3)?,
            "updated_at": r.get::<_, i64>(4)?,
            "generation": r.get::<_, i64>(5)?,
            "request_id": r.get::<_, Option<String>>(6)?,
            "spec": spec,
        }))
    })?;
    Ok(rows.next().transpose()?)
}

fn query_events(conn: &Connection, limit: usize) -> AdminResult<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT seq, session_id, type, payload_redacted, created_at
         FROM events ORDER BY seq DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map(rusqlite::params![limit as i64], |r| {
        let payload_text: String = r.get(3)?;
        let payload: Value = serde_json::from_str(&payload_text).unwrap_or(Value::Null);
        Ok(json!({
            "seq": r.get::<_, i64>(0)?,
            "session_id": r.get::<_, Option<String>>(1)?,
            "type": r.get::<_, String>(2)?,
            "payload": payload,
            "created_at": r.get::<_, i64>(4)?,
        }))
    })?;
    let mut out = Vec::new();
    for row in rows { out.push(row?); }
    Ok(out)
}

fn query_events_for_session(conn: &Connection, session_id: &str, limit: usize) -> AdminResult<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT seq, session_id, type, payload_redacted, created_at
         FROM events WHERE session_id = ?1 ORDER BY seq DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(rusqlite::params![session_id, limit as i64], |r| {
        let payload_text: String = r.get(3)?;
        let payload: Value = serde_json::from_str(&payload_text).unwrap_or(Value::Null);
        Ok(json!({
            "seq": r.get::<_, i64>(0)?,
            "session_id": r.get::<_, Option<String>>(1)?,
            "type": r.get::<_, String>(2)?,
            "payload": payload,
            "created_at": r.get::<_, i64>(4)?,
        }))
    })?;
    let mut out = Vec::new();
    for row in rows { out.push(row?); }
    Ok(out)
}

fn query_processes(conn: &Connection) -> AdminResult<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, pid, start_identity, group_identity, state, created_at, updated_at
         FROM processes ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "session_id": r.get::<_, String>(1)?,
            "pid": r.get::<_, i64>(2)?,
            "start_identity": r.get::<_, String>(3)?,
            "group_identity": r.get::<_, String>(4)?,
            "state": r.get::<_, String>(5)?,
            "created_at": r.get::<_, i64>(6)?,
            "updated_at": r.get::<_, i64>(7)?,
        }))
    })?;
    let mut out = Vec::new();
    for row in rows { out.push(row?); }
    Ok(out)
}

fn wait_session_output(ctx: &Ctx, id: &str) -> AdminResult<Output> {
    let mut client = ctx.connect()?;
    loop {
        let status = client
            .request("session.status", json!({"session_id": id}))
            .map_err(map_client_error)?;
        let state = status.get("session").and_then(|s| s.get("state")).and_then(Value::as_str).unwrap_or("");
        if matches!(state, "SUCCEEDED" | "FAILED" | "CANCELLED") {
            let report = client
                .request("report.get", json!({"session_id": id}))
                .map_err(map_client_error)?;
            let code = match state {
                "CANCELLED" => EXIT_CANCEL,
                "FAILED" => {
                    let events = report.get("events").and_then(Value::as_array).cloned().unwrap_or_default();
                    let verify_failed = events.iter().any(|ev| {
                        let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
                        let payload = ev.get("payload").cloned().unwrap_or(Value::Null);
                        let code_s = payload.get("code").and_then(Value::as_str).unwrap_or("");
                        let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
                        ty == "artifact.verification" || code_s.contains("VERIFY") || reason.contains("verif")
                    });
                    if verify_failed { EXIT_VERIFY } else { EXIT_BUILD }
                }
                _ => 0,
            };
            return Ok(Output::JsonCode(report, code));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn submit_retry(ctx: &Ctx, source_id: &str) -> AdminResult<Value> {
    let old = ctx.rpc("report.get", json!({"session_id": source_id}))?;
    let spec = old.pointer("/session/spec").cloned().unwrap_or(json!({}));
    let session = old.pointer("/session").and_then(Value::as_object);
    let workspace = session
        .and_then(|s| s.get("workspace_id"))
        .and_then(Value::as_str)
        .or_else(|| spec.get("workspace").and_then(Value::as_str))
        .ok_or_else(|| AdminErr::env("source session has no workspace path"))?;
    let artifact = spec.get("artifact").and_then(Value::as_str).unwrap_or("apk");
    let mut params = Map::new();
    params.insert("workspace".into(), json!(workspace));
    params.insert("artifact".into(), json!(artifact));
    for key in ["priority", "mode", "variant", "flavor", "framework", "toolchain_fingerprint"] {
        if let Some(v) = spec.get(key).and_then(Value::as_str) {
            params.insert(key.into(), json!(v));
        }
    }
    if spec.get("auto_cancel_on_critical").and_then(Value::as_bool) == Some(true) {
        params.insert("auto_cancel_on_critical".into(), json!(true));
    }
    ctx.rpc("session.submit", Value::Object(params))
}

fn cmd_sessions(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("sessions requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "attach" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("sessions attach requires ID"))?;
            wait_session_output(ctx, id)
        }
        "retry" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("sessions retry requires ID"))?;
            let submitted = submit_retry(ctx, id)?;
            let new_id = submitted.pointer("/session/id").and_then(Value::as_str).ok_or_else(|| AdminErr::coord("session.submit result missing session.id"))?.to_string();
            let mut out = wait_session_output(ctx, &new_id)?;
            if let Output::JsonCode(ref mut value, _) | Output::Json(ref mut value) = out {
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("retried_from".into(), json!(id));
                    obj.insert("submitted".into(), submitted.clone());
                }
            }
            Ok(out)
        }
        "priority" => {
            if rest.len() < 2 {
                return Err(AdminErr::usage("sessions priority requires ID LEVEL"));
            }
            let id = &rest[0];
            let level = rest[1].to_ascii_lowercase();
            if !matches!(level.as_str(), "low" | "normal" | "high" | "critical") {
                return Err(AdminErr::usage("priority must be one of: low, normal, high, critical"));
            }
            let value = ctx.rpc("session.set_priority", json!({"session_id": id, "priority": level}))?;
            Ok(Output::Json(value))
        }
        "history" => {
            let conn = db_required(ctx)?;
            let limit = optional_value_arg(rest, "--limit")?
                .map(|v| parse_u64_arg(&v, "--limit"))
                .transpose()?
                .unwrap_or(100)
                .clamp(1, 1000) as usize;
            let state = optional_value_arg(rest, "--state")?;
            let sessions = query_sessions(&conn, state.as_deref(), limit)?;
            Ok(Output::Json(json!({"kind": "sessions_history", "sessions": sessions, "limit": limit})))
        }
        "export" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("sessions export requires ID"))?;
            let report = ctx.rpc("report.get", json!({"session_id": id}))?;
            if let Some(out_path) = optional_value_arg(rest, "--output")? {
                let mut data = serde_json::to_vec_pretty(&report).map_err(|e| AdminErr::env(e.to_string()))?;
                data.push(b'\n');
                fs::write(&out_path, data)?;
                Ok(Output::Json(json!({"exported": true, "session_id": id, "output": out_path})))
            } else {
                Ok(Output::Json(report))
            }
        }
        "prune" => {
            let days = optional_value_arg(rest, "--days")?
                .map(|v| parse_u64_arg(&v, "--days"))
                .transpose()?
                .unwrap_or(30);
            let dry_run = flag_present(rest, "--dry-run");
            let cutoff_ms = now_ms().saturating_sub(days.saturating_mul(86_400_000));
            let conn = db_required(ctx)?;
            let mut stmt = conn.prepare(
                "SELECT id, state, updated_at FROM sessions
                 WHERE state IN ('SUCCEEDED','FAILED','CANCELLED') AND updated_at < ?1
                 ORDER BY updated_at ASC",
            )?;
            let ids: Vec<Value> = stmt
                .query_map(rusqlite::params![cutoff_ms as i64], |r| {
                    Ok(json!({"id": r.get::<_, String>(0)?, "state": r.get::<_, String>(1)?, "updated_at": r.get::<_, i64>(2)?}))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if dry_run {
                Ok(Output::Json(json!({"prune": true, "dry_run": true, "older_than_ms": cutoff_ms, "candidates": ids})))
            } else {
                Ok(Output::Json(json!({
                    "prune": true, "dry_run": false, "older_than_ms": cutoff_ms,
                    "candidates": ids, "deleted": 0,
                    "note": "session rows retained for durable history; use logs prune to remove old events"
                })))
            }
        }
        other => Err(AdminErr::usage(format!("unknown sessions subcommand {other:?}"))),
    }
}

fn recent_events_filtered(ctx: &Ctx, limit: usize, predicate: impl Fn(&Value) -> bool) -> AdminResult<Vec<Value>> {
    let conn = db_required(ctx)?;
    let events = query_events(&conn, 2000)?;
    Ok(events.into_iter().filter(|e| predicate(e)).take(limit).collect())
}

fn cmd_governor(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("governor requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "inspect" | "explain" => {
            let snapshot = ctx.rpc("governor.snapshot", json!({}))?;
            let mut out = json!({"kind": format!("governor_{}", sub), "snapshot": snapshot});
            if sub == "explain" {
                let pressure = snapshot.pointer("/governor/pressure").cloned().unwrap_or(Value::Null);
                let admission = snapshot.pointer("/governor/admission").cloned().unwrap_or(Value::Null);
                out["explanation"] = json!({
                    "pressure": pressure,
                    "admission": admission,
                    "policy": snapshot.get("policy").cloned().unwrap_or(Value::Null),
                    "basis": "governor snapshot generation/pressure/capacity; no separate decision history",
                });
            }
            Ok(Output::Json(out))
        }
        "reset" => Ok(Output::Json(json!({"kind": "governor_reset", "result": ctx.rpc("governor.reset", json!({}))?}))),
        "history" => {
            let limit = optional_value_arg(rest, "--limit")?
                .map(|v| parse_u64_arg(&v, "--limit"))
                .transpose()?
                .unwrap_or(100)
                .clamp(1, 1000) as usize;
            let events = recent_events_filtered(ctx, limit, |e| e.get("type").and_then(Value::as_str).map(|t| t.starts_with("governor.")).unwrap_or(false))?;
            Ok(Output::Json(json!({"kind": "governor_history", "events": events})))
        }
        other => Err(AdminErr::usage(format!("unknown governor subcommand {other:?}"))),
    }
}

fn cmd_scheduler(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("scheduler requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "decisions" => {
            let events = recent_events_filtered(ctx, 200, |e| {
                let t = e.get("type").and_then(Value::as_str).unwrap_or("");
                t.starts_with("scheduler.") || t == "session.state_changed" || t.starts_with("governor.pressure")
            })?;
            Ok(Output::Json(json!({"kind": "scheduler_decisions", "events": events})))
        }
        "fairness" => {
            let conn = db_required(ctx)?;
            let sessions = query_sessions(&conn, None, 500)?;
            let mut by_priority: BTreeMap<String, u64> = BTreeMap::new();
            let mut active = Vec::new();
            for s in &sessions {
                let state = s.get("state").and_then(Value::as_str).unwrap_or("");
                if matches!(state, "SUCCEEDED" | "FAILED" | "CANCELLED") { continue; }
                let p = s.pointer("/spec/priority").and_then(Value::as_str).unwrap_or("normal").to_string();
                *by_priority.entry(p.clone()).or_insert(0) += 1;
                active.push(json!({"id": s.get("id"), "state": state, "priority": p, "created_at": s.get("created_at")}));
            }
            Ok(Output::Json(json!({"kind": "scheduler_fairness", "active_sessions": active, "by_priority": by_priority})))
        }
        "policy" => {
            let snapshot = ctx.rpc("governor.snapshot", json!({}))?;
            let summary = ctx.rpc("report.get", json!({}))?;
            Ok(Output::Json(json!({"kind": "scheduler_policy", "policy": snapshot.get("policy").cloned().unwrap_or(Value::Null), "governor": snapshot.get("governor").cloned().unwrap_or(Value::Null), "cancel": summary.get("cancel").cloned().unwrap_or(Value::Null)})))
        }
        "simulate" => {
            let conn = db_required(ctx)?;
            let sessions = query_sessions(&conn, Some("QUEUED"), 500)?;
            let snapshot = ctx.rpc("governor.snapshot", json!({}))?;
            Ok(Output::Json(json!({"kind": "scheduler_simulate", "simulated": false, "note": "dry-run reservation planning requires profile-backed demands; showing current queue + governor instead", "queued": sessions, "governor": snapshot.get("governor").cloned().unwrap_or(Value::Null)})))
        }
        "graph" | "critical-path" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("scheduler graph requires ID"))?;
            let conn = db_required(ctx)?;
            let session = query_session_by_id(&conn, id)?.ok_or_else(|| AdminErr::usage(format!("session {id:?} not found")))?;
            let task = session.pointer("/spec/task").cloned().unwrap_or(Value::Null);
            let adapter = session.pointer("/spec/adapter").cloned().unwrap_or(Value::Null);
            Ok(Output::Json(json!({"kind": format!("scheduler_{sub}"), "session_id": id, "task": task, "adapter": adapter, "graph": null, "note": "Gradle is executed as an opaque session task; task-level dependency graph is not exposed (issue #15)"})))
        }
        other => Err(AdminErr::usage(format!("unknown scheduler subcommand {other:?}"))),
    }
}

fn cmd_hardware(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("hardware requires a subcommand"))?;
    match sub {
        "processes" => {
            let conn = db_required(ctx)?;
            let processes = query_processes(&conn)?;
            Ok(Output::Json(json!({"kind": "hardware_processes", "processes": processes})))
        }
        other => Err(AdminErr::usage(format!("unknown hardware subcommand {other:?}"))),
    }
}

fn cmd_recovery(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("recovery requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "status" => {
            let conn = db_required(ctx)?;
            let active = query_sessions(&conn, None, 1000)?.into_iter().filter(|s| {
                let st = s.get("state").and_then(Value::as_str).unwrap_or("");
                !matches!(st, "SUCCEEDED" | "FAILED" | "CANCELLED")
            }).collect::<Vec<_>>();
            let events = query_events(&conn, 1000)?;
            let interrupted: Vec<Value> = events.iter().filter(|e| e.get("type").and_then(Value::as_str) == Some("session.interrupted")).cloned().collect();
            let processes = query_processes(&conn)?;
            Ok(Output::Json(json!({
                "kind": "recovery_status",
                "active_sessions": active,
                "interrupted_events": interrupted,
                "process_rows": processes,
            })))
        }
        "inspect" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("recovery inspect requires SESSION_ID"))?;
            let conn = db_required(ctx)?;
            let session = query_session_by_id(&conn, id)?.ok_or_else(|| AdminErr::usage(format!("session {id:?} not found")))?;
            let events = query_events_for_session(&conn, id, 200)?;
            let processes: Vec<Value> = query_processes(&conn)?.into_iter().filter(|p| p.get("session_id").and_then(Value::as_str) == Some(id.as_str())).collect();
            Ok(Output::Json(json!({"kind": "recovery_inspect", "session": session, "events": events, "processes": processes})))
        }
        "cleanup" | "repair" => {
            let result = ctx.rpc("recovery.cleanup", json!({}))?;
            Ok(Output::Json(json!({"kind": format!("recovery_{sub}"), "result": result})))
        }
        "retry" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("recovery retry requires SESSION_ID"))?;
            let submitted = submit_retry(ctx, id)?;
            let new_id = submitted.pointer("/session/id").and_then(Value::as_str).ok_or_else(|| AdminErr::coord("submit missing id"))?.to_string();
            let out = wait_session_output(ctx, &new_id)?;
            Ok(out)
        }
        "journal" => {
            let db = ctx.home.join("state").join("journal.db");
            let size = fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
            Ok(Output::Json(json!({"kind": "recovery_journal", "path": db.display().to_string(), "exists": db.exists(), "size_bytes": size})))
        }
        "unlock" => {
            let target = rest.first().ok_or_else(|| AdminErr::usage("recovery unlock requires PATH"))?;
            let lock = ctx.home.join("run").join("coordinator.lock");
            if !ctx.socket.exists() {
                return Ok(Output::Json(json!({"kind": "recovery_unlock", "target": target, "coordinator_running": false, "lock_path": lock.display().to_string(), "released": false, "note": "no live socket; lock release happens on next coordinator start"})));
            }
            Ok(Output::Json(json!({"kind": "recovery_unlock", "target": target, "coordinator_running": true, "released": false, "note": "refusing to remove a lock while coordinator socket is live"})))
        }
        other => Err(AdminErr::usage(format!("unknown recovery subcommand {other:?}"))),
    }
}

fn cmd_logs_admin(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("logs requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "export" => {
            let session = optional_value_arg(rest, "--session")?;
            let output = optional_value_arg(rest, "--output")?;
            let params = match session {
                Some(s) => json!({"session_id": s}),
                None => json!({}),
            };
            let report = ctx.rpc("report.get", params)?;
            if let Some(path) = output {
                let mut data = serde_json::to_vec_pretty(&report).map_err(|e| AdminErr::env(e.to_string()))?;
                data.push(b'\n');
                fs::write(&path, data)?;
                Ok(Output::Json(json!({"exported": true, "output": path, "sanitized": true})))
            } else {
                Ok(Output::Json(report))
            }
        }
        "prune" => {
            let days = optional_value_arg(rest, "--days")?
                .map(|v| parse_u64_arg(&v, "--days"))
                .transpose()?
                .unwrap_or(30);
            let dry_run = flag_present(rest, "--dry-run");
            let cutoff_ms = now_ms().saturating_sub(days.saturating_mul(86_400_000));
            if dry_run {
                let conn = db_required(ctx)?;
                let removed: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM events WHERE created_at < ?1",
                    rusqlite::params![cutoff_ms as i64],
                    |r| r.get(0),
                )?;
                Ok(Output::Json(json!({"prune": true, "dry_run": true, "older_than_ms": cutoff_ms, "events_would_remove": removed})))
            } else {
                let result = ctx.rpc("events.prune", json!({"older_than_ms": cutoff_ms}))?;
                Ok(Output::Json(result))
            }
        }
        other => Err(AdminErr::usage(format!("unknown logs subcommand {other:?}"))),
    }
}

fn cmd_daemon_admin(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("daemon requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "logs" => {
            let lines = optional_value_arg(rest, "--lines")?
                .map(|v| parse_u64_arg(&v, "--lines"))
                .transpose()?
                .unwrap_or(100)
                .clamp(1, 2000) as usize;
            let read_tail = |path: &Path| -> Vec<String> {
                fs::read_to_string(path)
                    .map(|s| s.lines().rev().take(lines).collect::<Vec<_>>().into_iter().rev().map(str::to_string).collect())
                    .unwrap_or_default()
            };
            let out_log = ctx.home.join("coordinator.out.log");
            let err_log = ctx.home.join("coordinator.err.log");
            Ok(Output::Json(json!({
                "kind": "daemon_logs",
                "out_path": out_log.display().to_string(),
                "err_path": err_log.display().to_string(),
                "stdout": read_tail(&out_log),
                "stderr": read_tail(&err_log),
            })))
        }
        "gc" => {
            let cutoff_ms = now_ms().saturating_sub(30u64.saturating_mul(86_400_000));
            let result = ctx.rpc("events.prune", json!({"older_than_ms": cutoff_ms}))?;
            Ok(Output::Json(json!({"kind": "daemon_gc", "result": result})))
        }
        other => Err(AdminErr::usage(format!("unknown daemon subcommand {other:?}"))),
    }
}

fn cache_entries(conn: &Connection) -> AdminResult<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT c.key, c.digest, c.size, c.last_access,
                (SELECT COUNT(*) FROM leases l WHERE l.key = c.key AND l.expires_at > ?1) AS active_leases
         FROM cache_entries c ORDER BY c.last_access ASC, c.key ASC",
    )?;
    let now = now_ms() as i64;
    let rows = stmt.query_map(rusqlite::params![now], |r| {
        Ok(json!({
            "key": r.get::<_, String>(0)?,
            "digest": r.get::<_, String>(1)?,
            "size": r.get::<_, i64>(2)?,
            "last_access": r.get::<_, i64>(3)?,
            "active_leases": r.get::<_, i64>(4)?,
        }))
    })?;
    let mut out = Vec::new();
    for row in rows { out.push(row?); }
    Ok(out)
}

fn cache_verify(ctx: &Ctx) -> AdminResult<Value> {
    let conn = db_required(ctx)?;
    let entries = cache_entries(&conn)?;
    let root = ctx.home.join("state").join("cache").join("objects");
    let mut valid = 0u64;
    let mut invalid = Vec::new();
    let mut missing = Vec::new();
    for entry in &entries {
        let key = entry.get("key").and_then(Value::as_str).unwrap_or("");
        let expected = entry.get("digest").and_then(Value::as_str).unwrap_or("");
        let path = root.join(key);
        if !path.is_file() {
            missing.push(json!({"key": key, "path": path.display().to_string()}));
            continue;
        }
        let bytes = fs::read(&path)?;
        let actual = format!("b3-{}", blake3::hash(&bytes).to_hex());
        if actual == expected && bytes.len() as i64 == entry.get("size").and_then(Value::as_i64).unwrap_or(-1) {
            valid += 1;
        } else {
            invalid.push(json!({"key": key, "expected": expected, "actual": actual, "path": path.display().to_string()}));
        }
    }
    Ok(json!({"checked": entries.len(), "valid": valid, "invalid": invalid, "missing": missing}))
}

fn cmd_cache(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("cache requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "inspect" | "list" => {
            let conn = db_required(ctx)?;
            let entries = cache_entries(&conn)?;
            let root = ctx.home.join("state").join("cache");
            let total: i64 = entries.iter().filter_map(|e| e.get("size").and_then(Value::as_i64)).sum();
            let stats = ctx.rpc("cache.stats", json!({})).ok();
            Ok(Output::Json(json!({
                "kind": "cache_entries",
                "root": root.display().to_string(),
                "entries": entries,
                "total_bytes": total,
                "stats": stats,
            })))
        }
        "verify" => Ok(Output::Json(json!({"kind": "cache_verify", "result": cache_verify(ctx)?}))),
        "prune" => {
            let dry_run = flag_present(rest, "--dry-run");
            let conn = db_required(ctx)?;
            let entries = cache_entries(&conn)?;
            let removable: Vec<Value> = entries.into_iter().filter(|e| e.get("active_leases").and_then(Value::as_i64) == Some(0)).collect();
            if dry_run {
                Ok(Output::Json(json!({"dry_run": true, "would_remove": removable})))
            } else {
                let result = ctx.rpc("cache.clear", json!({}))?;
                Ok(Output::Json(json!({"dry_run": false, "candidates": removable, "result": result})))
            }
        }
        "gc" => Ok(Output::Json(json!({"kind": "cache_gc", "result": ctx.rpc("cache.gc", json!({}))?}))),
        "set" => {
            let _ = optional_value_arg(rest, "--limit")?;
            Err(AdminErr::env("cache max size is an immutable per-process startup option (--cache-max-mb); restart the coordinator with --cache-max-mb N to change it"))
        }
        "export" => {
            let out_path = rest.first().ok_or_else(|| AdminErr::usage("cache export requires PATH"))?;
            let conn = db_required(ctx)?;
            let entries = cache_entries(&conn)?;
            let root = ctx.home.join("state").join("cache");
            let manifest = json!({"kind": "hope_cache_manifest", "version": 1, "root": root.display().to_string(), "entries": entries});
            write_json_private(Path::new(out_path), &manifest)?;
            Ok(Output::Json(json!({"exported": true, "output": out_path, "entries": manifest["entries"].as_array().map(Vec::len).unwrap_or(0), "note": "metadata manifest only; object bytes remain under the cache root"})))
        }
        "import" => {
            let src = rest.first().ok_or_else(|| AdminErr::usage("cache import requires PATH"))?;
            let text = fs::read_to_string(src)?;
            let manifest: Value = serde_json::from_str(&text).map_err(|e| AdminErr::usage(format!("invalid cache manifest: {e}")))?;
            if manifest.get("kind").and_then(Value::as_str) != Some("hope_cache_manifest") {
                return Err(AdminErr::usage("not a hope_cache_manifest file"));
            }
            Ok(Output::Json(json!({"imported": false, "validated": true, "source": src, "note": "cache objects are content-addressed and coordinator-owned; manifest validated read-only"})))
        }
        other => Err(AdminErr::usage(format!("unknown cache subcommand {other:?}"))),
    }
}

fn sha256_file(path: &Path) -> AdminResult<(String, u64)> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break; }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

fn collect_artifacts(ctx: &Ctx) -> AdminResult<Vec<Value>> {
    let Some(conn) = ctx.db()? else { return Ok(Vec::new()); };
    let mut stmt = conn.prepare(
        "SELECT seq, session_id, payload_redacted, created_at FROM events
         WHERE type = 'artifact.verification' ORDER BY seq DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut by_path: BTreeMap<String, Value> = BTreeMap::new();
    for row in rows {
        let (seq, session_id, payload_text, created_at) = row?;
        let payload: Value = serde_json::from_str(&payload_text).unwrap_or(Value::Null);
        if payload.get("verified").and_then(Value::as_bool) != Some(true) { continue; }
        if let Some(items) = payload.get("artifacts").and_then(Value::as_array) {
            for item in items {
                let path = item.get("path").and_then(Value::as_str).unwrap_or("").to_string();
                if path.is_empty() || by_path.contains_key(&path) { continue; }
                let p = Path::new(&path);
                let exists = p.is_file();
                let (sha256, actual_size) = if exists {
                    match sha256_file(p) { Ok(v) => (Some(v.0), Some(v.1)), Err(_) => (None, None) }
                } else { (None, None) };
                let id = match &sha256 { Some(h) => format!("sha256:{h}"), None => format!("path:{path}") };
                by_path.insert(path.clone(), json!({
                    "id": id,
                    "session_id": session_id,
                    "seq": seq,
                    "created_at": created_at,
                    "path": path,
                    "kind": item.get("kind").cloned().unwrap_or(Value::Null),
                    "size": item.get("size").cloned().unwrap_or(Value::Null),
                    "size_on_disk": actual_size,
                    "verifier": item.get("verifier").cloned().unwrap_or(Value::Null),
                    "metadata": item.get("metadata").cloned().unwrap_or(Value::Null),
                    "exists": exists,
                    "sha256": sha256,
                }));
            }
        }
    }
    Ok(by_path.into_values().collect())
}

fn resolve_artifact(ctx: &Ctx, ident: &str) -> AdminResult<Value> {
    let artifacts = collect_artifacts(ctx)?;
    if let Some(found) = artifacts.iter().find(|a| a.get("id").and_then(Value::as_str) == Some(ident) || a.get("path").and_then(Value::as_str) == Some(ident)) {
        return Ok(found.clone());
    }
    let path = Path::new(ident);
    if path.is_file() {
        let (sha, size) = sha256_file(path)?;
        return Ok(json!({"id": format!("sha256:{sha}"), "path": ident, "sha256": sha, "size": size, "size_on_disk": size, "exists": true, "discovered": false}));
    }
    Err(AdminErr::usage(format!("artifact {ident:?} not found in session history or filesystem")))
}

fn cmd_artifacts(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("artifacts requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "list" => {
            let artifacts = collect_artifacts(ctx)?;
            let mut with_rel = artifacts.clone();
            // keep raw
            for a in with_rel.iter_mut() { if let Some(obj) = a.as_object_mut() { obj.insert("relative".into(), json!(true)); } }
            let list = with_rel.into_iter().map(|mut a| { if let Some(obj) = a.as_object_mut() { obj.remove("relative"); } a }).collect::<Vec<_>>();
            Ok(Output::Json(json!({"kind": "artifacts", "artifacts": list})))
        }
        "inspect" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("artifacts inspect requires ID_OR_PATH"))?;
            Ok(Output::Json(json!({"kind": "artifact", "artifact": resolve_artifact(ctx, id)?})))
        }
        "checksum" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("artifacts checksum requires ID_OR_PATH"))?;
            let artifact = resolve_artifact(ctx, id)?;
            let path = artifact.get("path").and_then(Value::as_str).ok_or_else(|| AdminErr::usage("artifact has no path"))?;
            let (sha, size) = sha256_file(Path::new(path))?;
            Ok(Output::Json(json!({"path": path, "algorithm": "sha256", "sha256": sha, "size": size})))
        }
        "path" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("artifacts path requires ID_OR_PATH"))?;
            let artifact = resolve_artifact(ctx, id)?;
            Ok(Output::Json(json!({"id": artifact.get("id"), "path": artifact.get("path"), "exists": artifact.get("exists")})))
        }
        "verify" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("artifacts verify requires ID_OR_PATH"))?;
            let artifact = resolve_artifact(ctx, id)?;
            let path = artifact.get("path").and_then(Value::as_str).ok_or_else(|| AdminErr::usage("artifact has no path"))?;
            let result = ctx.rpc("artifact.verify", json!({"path": path}))?;
            Ok(Output::Json(json!({"artifact_id": artifact.get("id"), "path": path, "verify": result})))
        }
        "export" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("artifacts export requires ID_OR_PATH"))?;
            let output = optional_value_arg(rest, "--output")? .or(optional_value_arg(rest, "-o")?)
                .ok_or_else(|| AdminErr::usage("artifacts export requires --output PATH"))?;
            let artifact = resolve_artifact(ctx, id)?;
            let src = artifact.get("path").and_then(Value::as_str).ok_or_else(|| AdminErr::usage("artifact has no path"))?;
            if !Path::new(src).is_file() {
                return Err(AdminErr::env(format!("artifact file does not exist: {src}")));
            }
            if let Some(parent) = Path::new(&output).parent() {
                if !parent.as_os_str().is_empty() { fs::create_dir_all(parent)?; }
            }
            fs::copy(src, &output)?;
            let (sha, size) = sha256_file(Path::new(&output))?;
            Ok(Output::Json(json!({"exported": true, "source": src, "output": output, "size": size, "sha256": sha})))
        }
        "prune" => {
            let artifacts = collect_artifacts(ctx)?;
            let missing: Vec<Value> = artifacts.into_iter().filter(|a| a.get("exists").and_then(Value::as_bool) == Some(false)).collect();
            Ok(Output::Json(json!({"prune": true, "missing_artifacts": missing, "deleted": 0, "note": "artifact files are build outputs; Hope never deletes them automatically"})))
        }
        other => Err(AdminErr::usage(format!("unknown artifacts subcommand {other:?}"))),
    }
}

fn permission_check(label: &str, path: &Path, required: bool, check_socket: bool) -> AdminResult<Value> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::fs::MetadataExt;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o777;
            let is_socket = meta.file_type().is_socket();
            let kind_ok = if check_socket { is_socket } else { meta.file_type().is_dir() || meta.file_type().is_file() };
            let private_ok = if check_socket { true } else { mode & 0o077 == 0 };
            Ok(json!({
                "label": label, "path": path.display().to_string(), "exists": true,
                "mode": format!("{:04o}", mode), "uid": meta.uid(), "private": private_ok,
                "kind_ok": kind_ok, "ok": kind_ok && private_ok,
            }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({
            "label": label, "path": path.display().to_string(), "exists": false,
            "required": required, "ok": !required,
        })),
        Err(e) => Err(AdminErr::env(format!("cannot inspect {}: {e}", path.display()))),
    }
}

fn security_permissions(ctx: &Ctx) -> AdminResult<Value> {
    let checks = vec![
        permission_check("home", &ctx.home, true, false)?,
        permission_check("state", &ctx.home.join("state"), true, false)?,
        permission_check("run", &ctx.home.join("run"), true, false)?,
        permission_check("coordinator_socket", &ctx.socket, false, true)?,
        permission_check("config", &ctx.config_path(), false, false)?,
        permission_check("projects", &ctx.projects_path(), false, false)?,
        permission_check("journal", &ctx.home.join("state").join("journal.db"), false, false)?,
    ];
    let ok = checks.iter().all(|c| c.get("ok").and_then(Value::as_bool).unwrap_or(false));
    Ok(json!({"ok": ok, "checks": checks}))
}

fn security_engine(ctx: &Ctx) -> AdminResult<Value> {
    let hello = ctx.rpc("hello", json!({}))?;
    let snapshot = ctx.rpc("governor.snapshot", json!({}))?;
    let healthy = snapshot.pointer("/policy/healthy").and_then(Value::as_bool).unwrap_or(false);
    let engine = snapshot.pointer("/policy/engine").and_then(Value::as_str).unwrap_or("unknown");
    let protocol_ok = hello.get("protocol_version").and_then(Value::as_u64) == Some(1);
    Ok(json!({"ok": healthy && protocol_ok, "protocol_ok": protocol_ok, "policy_engine": engine, "policy_healthy": healthy, "hello": hello}))
}

fn cmd_security(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("security requires a subcommand"))?;
    let value = match sub {
        "permissions" => security_permissions(ctx)?,
        "verify-engine" => security_engine(ctx)?,
        "verify-cache" => json!({"ok": cache_verify(ctx).map(|r| r.get("invalid").and_then(Value::as_array).map(Vec::is_empty).unwrap_or(false)).unwrap_or(false), "cache": cache_verify(ctx)?}),
        "inspect-ipc" => {
            let hello = ctx.rpc("hello", json!({}))?;
            let sock = permission_check("coordinator_socket", &ctx.socket, true, true)?;
            json!({"socket": sock, "hello": hello})
        }
        "report" | "audit" => {
            let perms = security_permissions(ctx)?;
            let engine = security_engine(ctx)?;
            let cache = cache_verify(ctx)?;
            json!({
                "ok": perms.get("ok").and_then(Value::as_bool).unwrap_or(false)
                    && engine.get("ok").and_then(Value::as_bool).unwrap_or(false)
                    && cache.get("invalid").and_then(Value::as_array).map(Vec::is_empty).unwrap_or(false),
                "permissions": perms, "engine": engine, "cache": cache,
                "telemetry": "local-only; no mandatory telemetry",
            })
        }
        other => return Err(AdminErr::usage(format!("unknown security subcommand {other:?}"))),
    };
    Ok(Output::Json(value))
}

fn resolve_result_dir(raw: &str) -> AdminResult<PathBuf> {
    let direct = PathBuf::from(raw);
    if direct.is_dir() {
        return Ok(direct);
    }
    let base = std::env::var_os("HOPE_BENCHMARK_RESULTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("benchmarks/results"));
    let candidate = base.join(raw);
    if candidate.is_dir() {
        return Ok(candidate);
    }
    Err(AdminErr::usage(format!(
        "benchmark result {raw:?} not found (checked {raw} and {})",
        candidate.display()
    )))
}

fn read_summary(dir: &Path) -> AdminResult<Value> {
    let path = dir.join("summary.json");
    let text = fs::read_to_string(&path)
        .map_err(|e| AdminErr::usage(format!("cannot read {}: {e}", path.display())))?;
    serde_json::from_str(&text).map_err(|e| AdminErr::usage(format!("invalid summary JSON: {e}")))
}

fn read_raw(dir: &Path) -> AdminResult<Vec<Value>> {
    let path = dir.join("raw.jsonl");
    let text = fs::read_to_string(&path)
        .map_err(|e| AdminErr::usage(format!("cannot read {}: {e}", path.display())))?;
    Ok(text.lines().filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect())
}

fn compare_summaries(a: &Value, b: &Value) -> Value {
    let mut conditions = Map::new();
    let names: Vec<String> = ["B0", "B1", "B2", "B3", "B4"].iter().map(|s| s.to_string()).collect();
    for cond in names {
        let ca = a.pointer(&format!("/conditions/{cond}"));
        let cb = b.pointer(&format!("/conditions/{cond}"));
        if ca.is_none() && cb.is_none() { continue; }
        let metric = |v: Option<&Value>, key: &str| v.and_then(|c| c.pointer(&format!("/{key}/median"))).and_then(Value::as_f64);
        let mut entry = Map::new();
        for key in ["makespan_ms", "peak_managed_memory_bytes", "responsiveness_p95_ms", "swap_delta_bytes", "pressure_warning_duration_ms", "cpu_seconds_observed"] {
            let ma = metric(ca, key);
            let mb = metric(cb, key);
            let delta_pct = match (ma, mb) {
                (Some(x), Some(y)) if x != 0.0 => Some(((y - x) / x) * 100.0),
                _ => None,
            };
            entry.insert(key.to_string(), json!({"a": ma, "b": mb, "delta_percent": delta_pct.map(|v| (v * 100.0).round() / 100.0)}));
        }
        conditions.insert(cond, Value::Object(entry));
    }
    json!({"kind": "benchmark_compare", "conditions": conditions})
}

fn cmd_benchmark(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let _ = ctx;
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("benchmark requires a subcommand: compare|report|export|profile"))?;
    let rest = &args[1..];
    match sub {
        "report" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("benchmark report requires ID"))?;
            let dir = resolve_result_dir(id)?;
            let summary = read_summary(&dir)?;
            let env_path = dir.join("environment.json");
            let environment = fs::read_to_string(env_path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
            Ok(Output::Json(json!({"kind": "benchmark_report", "id": id, "dir": dir.display().to_string(), "summary": summary, "environment": environment})))
        }
        "export" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("benchmark export requires ID"))?;
            let format = optional_value_arg(rest, "--format")?.unwrap_or_else(|| "json".into());
            if format != "json" { return Err(AdminErr::usage("benchmark export supports --format json only")); }
            let dir = resolve_result_dir(id)?;
            let summary = read_summary(&dir)?;
            let raw = read_raw(&dir)?;
            let env_path = dir.join("environment.json");
            let environment = fs::read_to_string(env_path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
            Ok(Output::Json(json!({"kind": "benchmark_export", "id": id, "summary": summary, "environment": environment, "raw": raw})))
        }
        "compare" => {
            if rest.len() < 2 { return Err(AdminErr::usage("benchmark compare requires A B")); }
            let a = read_summary(&resolve_result_dir(&rest[0])?)?;
            let b = read_summary(&resolve_result_dir(&rest[1])?)?;
            Ok(Output::Json(compare_summaries(&a, &b)))
        }
        "profile" => cmd_profile(rest),
        other => Err(AdminErr::usage(format!("unknown benchmark subcommand {other:?}"))),
    }
}

fn cmd_profile(args: &[String]) -> AdminResult<Output> {
    let id = args.first().ok_or_else(|| AdminErr::usage("profile requires ID_OR_PATH"))?;
    let dir = resolve_result_dir(id)?;
    let raw = read_raw(&dir)?;
    let timeline = flag_present(args, "--timeline");
    let memory = flag_present(args, "--memory");
    let cpu = flag_present(args, "--cpu");
    if timeline {
        return Ok(Output::Json(json!({"kind": "profile_timeline", "id": id, "samples": raw})));
    }
    let mut out = Map::new();
    for cond in ["B0", "B1", "B2", "B3", "B4"] {
        let rows: Vec<&Value> = raw.iter().filter(|r| r.get("condition").and_then(Value::as_str) == Some(cond)).collect();
        if rows.is_empty() { continue; }
        let pick = |f: &str| -> Value {
            let vals: Vec<f64> = rows.iter().filter_map(|r| r.get(f).and_then(Value::as_f64)).collect();
            if vals.is_empty() {
                json!({"count": 0, "median": null, "min": null, "max": null})
            } else {
                let mut sorted = vals.clone();
                sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let median = if sorted.len() % 2 == 0 { (sorted[sorted.len()/2 - 1] + sorted[sorted.len()/2]) / 2.0 } else { sorted[sorted.len()/2] };
                json!({"count": vals.len(), "median": median, "min": sorted[0], "max": sorted[sorted.len()-1]})
            }
        };
        let mut entry = Map::new();
        if memory || (!memory && !cpu) { entry.insert("peak_managed_memory_bytes".into(), pick("peak_managed_memory_bytes")); }
        if cpu || (!memory && !cpu) { entry.insert("cpu_seconds_observed".into(), pick("cpu_seconds_observed")); }
        if !memory && !cpu { entry.insert("makespan_ms".into(), pick("makespan_ms")); }
        out.insert(cond.into(), Value::Object(entry));
    }
    Ok(Output::Json(json!({"kind": "profile", "id": id, "metrics": out, "samples": raw.len()})))
}

fn cmd_toolchain(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("toolchain requires a subcommand"))?;
    let rest = &args[1..];
    let report = ctx.rpc("toolchain.report", json!({}))?;
    match sub {
        "inspect" => {
            let name = rest.first().map(String::as_str).ok_or_else(|| AdminErr::usage("toolchain inspect requires NAME"))?;
            let key = match name.to_ascii_lowercase().as_str() {
                "android" | "sdk" | "android-sdk" | "android_sdk" => "android_sdk",
                "java" | "jdk" => "jdk",
                "gradle" => "gradle",
                "flutter" => "flutter",
                "node" | "hermes" | "kotlin" => {
                    return Ok(Output::Json(json!({"kind": "toolchain_inspect", "subject": name, "found": false, "note": "not probed by coordinator doctor report", "report": report})));
                }
                other => return Err(AdminErr::usage(format!("unknown toolchain subject {other:?}"))),
            };
            let subject = report.get(key).cloned().unwrap_or(Value::Null);
            Ok(Output::Json(json!({"kind": "toolchain_inspect", "subject": name, "key": key, "toolchain": subject, "report": report})))
        }
        "set" => {
            if rest.len() < 2 { return Err(AdminErr::usage("toolchain set requires NAME PATH")); }
            let name = rest[0].to_ascii_lowercase();
            let path = fs::canonicalize(&rest[1]).map_err(|e| AdminErr::env(format!("cannot resolve toolchain path {}: {e}", rest[1])))?;
            let mut cfg = load_json_object(&ctx.config_path(), default_config())?;
            if !cfg.get("toolchain").map(Value::is_object).unwrap_or(false) { cfg["toolchain"] = json!({}); }
            cfg["toolchain"][&name] = json!(path.display().to_string());
            validate_config_value(&cfg)?;
            write_json_private(&ctx.config_path(), &cfg)?;
            Ok(Output::Json(json!({"saved": true, "toolchain": name, "path": path.display().to_string(), "applied": false, "note": "coordinator uses startup --android-sdk/--jdk-home/--apksigner/--jarsigner flags or HOPE_* env; restart with the configured path to apply"})))
        }
        "install" => {
            let name = rest.first().map(String::as_str).ok_or_else(|| AdminErr::usage("toolchain install requires NAME"))?;
            Ok(Output::Json(json!({"installed": false, "consent_required": true, "toolchain": name, "note": "Hope never auto-installs or replaces toolchains; install with the platform package manager or upstream SDK manager, then configure --android-sdk/--jdk-home"})))
        }
        other => Err(AdminErr::usage(format!("unknown toolchain subcommand {other:?}"))),
    }
}

const EXPERIMENTAL_FEATURES: &[(&str, &str)] = &[
    ("blood-check", "Report the installed Blood compiler version and feature dependency."),
    ("ipc-benchmark", "Measure local Unix-socket hello round-trip latency (real requests)."),
    ("scheduler-test", "Run the governor crate test suite from the repository checkout."),
    ("engine-test", "Run coordinator library tests from the repository checkout."),
    ("native-build", "Experimental native build command path; uses normal hope build."),
    ("dag-inspect", "Inspect opaque session task metadata (no Gradle task graph)."),
];

fn experimental_path(ctx: &Ctx) -> PathBuf { ctx.home.join("experimental.json") }

fn load_experimental(ctx: &Ctx) -> AdminResult<Value> {
    load_json_object(&experimental_path(ctx), json!({"enabled": []}))
}

fn cmd_experimental(ctx: &Ctx, args: &[String]) -> AdminResult<Output> {
    let sub = args.first().map(String::as_str).ok_or_else(|| AdminErr::usage("experimental requires a subcommand"))?;
    let rest = &args[1..];
    match sub {
        "list" => {
            let doc = load_experimental(ctx)?;
            let enabled: Vec<String> = doc.get("enabled").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
            let features: Vec<Value> = EXPERIMENTAL_FEATURES.iter().map(|(name, desc)| json!({"name": name, "description": desc, "enabled": enabled.contains(&name.to_string())})).collect();
            Ok(Output::Json(json!({"kind": "experimental_features", "features": features})))
        }
        "enable" | "disable" => {
            let name = rest.first().ok_or_else(|| AdminErr::usage(format!("experimental {sub} requires FEATURE")))?;
            if !EXPERIMENTAL_FEATURES.iter().any(|(n, _)| n == name) {
                return Err(AdminErr::usage(format!("unknown experimental feature {name:?}")));
            }
            let mut doc = load_experimental(ctx)?;
            let mut enabled: Vec<String> = doc.get("enabled").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
            if sub == "enable" {
                if !enabled.contains(name) { enabled.push(name.clone()); }
            } else {
                enabled.retain(|n| n != name);
            }
            doc["enabled"] = json!(enabled);
            write_json_private(&experimental_path(ctx), &doc)?;
            Ok(Output::Json(json!({"feature": name, "enabled": sub == "enable", "path": experimental_path(ctx).display().to_string()})))
        }
        "blood-check" => {
            let output = Command::new("blood").arg("--version").output();
            match output {
                Ok(o) => Ok(Output::Json(json!({
                    "found": true, "exit_code": o.status.code(),
                    "version": String::from_utf8_lossy(&o.stdout).trim().to_string(),
                    "stderr": String::from_utf8_lossy(&o.stderr).trim().to_string(),
                }))),
                Err(e) => Ok(Output::Json(json!({"found": false, "error": e.to_string()}))),
            }
        }
        "ipc-benchmark" => {
            let count: usize = optional_value_arg(rest, "--count")?
                .map(|v| parse_u64_arg(&v, "--count"))
                .transpose()?
                .unwrap_or(20)
                .clamp(1, 1000) as usize;
            let mut client = ctx.connect()?;
            let mut samples = Vec::new();
            for _ in 0..count {
                let start = Instant::now();
                client.request("hello", json!({})).map_err(map_client_error)?;
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            let mut sorted = samples.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let p95_idx = (((sorted.len() as f64) * 0.95).ceil() as usize).saturating_sub(1).min(sorted.len() - 1);
            Ok(Output::Json(json!({
                "kind": "ipc_benchmark", "requests": count,
                "min_ms": sorted[0], "median_ms": sorted[sorted.len()/2], "p95_ms": sorted[p95_idx], "max_ms": sorted[sorted.len()-1],
            })))
        }
        "scheduler-test" | "engine-test" => {
            let manifest = PathBuf::from("core/rust/Cargo.toml");
            if !manifest.is_file() {
                return Err(AdminErr::env("run from the Hope repository root (core/rust/Cargo.toml not found)"));
            }
            let pkg = if sub == "scheduler-test" { "hope-governor" } else { "hope-coordinator" };
            let output = Command::new("cargo")
                .args(["test", "--manifest-path", manifest.to_str().unwrap_or("core/rust/Cargo.toml"), "-p", pkg, "--offline", "--quiet"])
                .output()
                .map_err(|e| AdminErr::env(format!("cannot run cargo: {e}")))?;
            Ok(Output::Json(json!({
                "kind": format!("experimental_{sub}"), "package": pkg, "exit_code": output.status.code(),
                "stdout_tail": String::from_utf8_lossy(&output.stdout).lines().rev().take(20).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"),
                "stderr_tail": String::from_utf8_lossy(&output.stderr).lines().rev().take(20).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"),
            })))
        }
        "dag-inspect" => {
            let id = rest.first().ok_or_else(|| AdminErr::usage("experimental dag-inspect requires SESSION_ID"))?;
            let conn = db_required(ctx)?;
            let s = query_session_by_id(&conn, id)?.ok_or_else(|| AdminErr::usage(format!("session {id:?} not found")))?;
            Ok(Output::Json(json!({"kind": "experimental_dag", "session_id": id, "task": s.pointer("/spec/task"), "adapter": s.pointer("/spec/adapter"), "graph": null, "note": "opaque Gradle session task"})))
        }
        "native-build" => Err(AdminErr::usage("experimental native-build uses the normal `hope build --apk|--aab` command")),
        other => Err(AdminErr::usage(format!("unknown experimental subcommand {other:?}"))),
    }
}

fn run() -> AdminResult<u8> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let (ctx, args) = Ctx::parse(raw)?;
    let command = args.first().ok_or_else(|| AdminErr::usage("missing extended command"))?.as_str();
    let rest = &args[1..];
    let out = match command {
        "config" => cmd_config(&ctx, rest)?,
        "projects" => cmd_projects(&ctx, rest)?,
        "adapters" => cmd_adapters(&ctx, rest)?,
        "sessions" => cmd_sessions(&ctx, rest)?,
        "governor" => cmd_governor(&ctx, rest)?,
        "scheduler" => cmd_scheduler(&ctx, rest)?,
        "hardware" => cmd_hardware(&ctx, rest)?,
        "recovery" => cmd_recovery(&ctx, rest)?,
        "logs" => cmd_logs_admin(&ctx, rest)?,
        "daemon" => cmd_daemon_admin(&ctx, rest)?,
        "cache" => cmd_cache(&ctx, rest)?,
        "artifacts" => cmd_artifacts(&ctx, rest)?,
        "security" => cmd_security(&ctx, rest)?,
        "benchmark" => cmd_benchmark(&ctx, rest)?,
        "profile" => cmd_profile(rest)?,
        "toolchain" => cmd_toolchain(&ctx, rest)?,
        "experimental" => cmd_experimental(&ctx, rest)?,
        "completion" => cmd_completion(rest)?,
        "update" => cmd_update()?,
        other => return Err(AdminErr::usage(format!("unknown extended command {other:?}"))),
    };
    print_output(out)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("hope: {}", e.message);
            ExitCode::from(e.code)
        }
    }
}
