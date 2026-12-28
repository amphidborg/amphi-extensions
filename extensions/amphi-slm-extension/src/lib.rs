#![allow(unsafe_code)]

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use amphi_sdk::prelude::*;
use amphi_slm_protocol::{
    PROTOCOL_VERSION, REQUIRED_RUNTIME_CAPABILITIES, health_request, send_request,
};
use serde_json::{Value, json};
use sha2::Digest;

const PUBLIC_SCHEMA: u32 = 2200;
const CHECK_TIMEOUT: Duration = Duration::from_millis(250);
const GENERATE_TIMEOUT: Duration = Duration::from_secs(60);
const MODEL_STORE_ENV: &str = "AMPHI_SLM_MODEL_STORE";
const SOURCE_MAX_QUERY_BYTES: usize = 64 * 1024;
const SOURCE_MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;
const ASK_MAX_CONTEXT_BYTES: usize = 256 * 1024;
const KNOWLEDGE_MAX_CHUNK_SIZE: usize = 16 * 1024;
const KNOWLEDGE_MAX_OVERLAP: usize = 4 * 1024;
const KNOWLEDGE_LSH_BITS: usize = 8;
static HOST_SERVICE: AtomicUsize = AtomicUsize::new(0);
static FUNCTION_HOST_SERVICE: AtomicUsize = AtomicUsize::new(0);

fn error(state: &str, message: impl Into<String>) -> amphi_sdk::Error {
    amphi_sdk::Error::new(state, message)
}

fn host(
    context: *const CommandContext,
    operation: &str,
    request: Value,
) -> amphi_sdk::Result<Value> {
    let service = HOST_SERVICE.load(Ordering::Acquire) as *const CommandHostService;
    if service.is_null() {
        return Err(error("XX000", "Amphi command host service is unavailable"));
    }
    amphi_sdk::command_host_json(service, context, operation, &request)
}

fn function_host(operation: &str, request: Value) -> amphi_sdk::Result<Value> {
    let service = FUNCTION_HOST_SERVICE.load(Ordering::Acquire) as *const FunctionHostService;
    if service.is_null() {
        return Err(error("XX000", "Amphi function host service is unavailable"));
    }
    amphi_sdk::function_host_json(service, operation, &request)
}

fn oid(object: &Value) -> amphi_sdk::Result<u32> {
    object
        .get("oid")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| error("XX000", "extension object has no valid OID"))
}

fn field<'a>(object: &'a Value, name: &str) -> Option<&'a Value> {
    object
        .get("fields")?
        .as_array()?
        .iter()
        .find(|value| value.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|value| value.get("value"))
}

fn field_text(object: &Value, name: &str) -> Option<String> {
    field(object, name).and_then(|value| {
        value
            .as_str()
            .map(str::to_owned)
            .or_else(|| value.as_i64().map(|v| v.to_string()))
    })
}

fn field_i64(object: &Value, name: &str) -> Option<i64> {
    field(object, name).and_then(Value::as_i64)
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn valid_socket(value: &str) -> bool {
    value.starts_with('/') && value.len() <= 4096 && !value.as_bytes().contains(&0)
}

fn refresh_schedule_name(knowledge: &str) -> String {
    let mut digest = sha2::Sha256::new();
    digest.update(knowledge.as_bytes());
    format!("slm_refresh_{:x}", digest.finalize())[..31].to_owned()
}

fn parse_refresh_interval(value: &str) -> amphi_sdk::Result<u64> {
    let parts = value.split_whitespace().collect::<Vec<_>>();
    if parts.len() != 2 {
        return Err(error("22023", "refresh interval must be '<number> <unit>'"));
    }
    let amount = parts[0].parse::<u64>().map_err(|_| error("22023", "refresh interval amount must be an integer"))?;
    let multiplier = match parts[1].to_ascii_lowercase().as_str() {
        "second" | "seconds" => 1_u64,
        "minute" | "minutes" => 60,
        "hour" | "hours" => 3_600,
        "day" | "days" => 86_400,
        "microsecond" | "microseconds" => 0,
        _ => return Err(error("22023", "refresh interval unit must be microseconds, seconds, minutes, hours or days")),
    };
    if parts[1].eq_ignore_ascii_case("microsecond") || parts[1].eq_ignore_ascii_case("microseconds") {
        return Ok(amount);
    }
    amount.checked_mul(multiplier).and_then(|seconds| seconds.checked_mul(1_000_000)).ok_or_else(|| error("22023", "refresh interval is too large"))
}

fn knowledge_restore_sql(object: &Value) -> amphi_sdk::Result<String> {
    let name = object.get("name").and_then(Value::as_str).ok_or_else(|| error("XX000", "SLM knowledge name is absent"))?;
    let model_name = field_text(object, "model_name").ok_or_else(|| error("XX000", "SLM knowledge model is absent"))?;
    let source_names = knowledge_source_names(object)?;
    let source_sql = if source_names.len() == 1 { format!("SOURCE {}", source_names[0]) } else { format!("SOURCES {}", source_names.join(",")) };
    let chunk_size = field_i64(object, "chunk_size").ok_or_else(|| error("XX000", "SLM knowledge chunk size is absent"))?;
    let overlap = field_i64(object, "overlap").ok_or_else(|| error("XX000", "SLM knowledge overlap is absent"))?;
    let mut sql = format!("EXTENSION slm REGISTER KNOWLEDGE {name} MODEL {model_name} {source_sql} CHUNK_SIZE {chunk_size} OVERLAP {overlap};");
    if let Some(mode) = field_text(object, "refresh_mode") {
        sql.push_str(&format!(" EXTENSION slm ALTER KNOWLEDGE {name} SET REFRESH MODE {};", mode.to_ascii_uppercase()));
    }
    if let Some(every_us) = field_i64(object, "schedule_every_us").and_then(|value| u64::try_from(value).ok()).filter(|value| *value > 0) {
        sql.push_str(&format!(" EXTENSION slm ALTER KNOWLEDGE {name} SET REFRESH EVERY '{every_us} microseconds';"));
        if field_text(object, "schedule_state").as_deref() == Some("disabled") {
            sql.push_str(&format!(" EXTENSION slm ALTER KNOWLEDGE {name} DISABLE REFRESH;"));
        }
    }
    Ok(sql)
}

fn alter_knowledge_fields(context: *const CommandContext, knowledge: &Value, replacements: &[(&str, Value)]) -> amphi_sdk::Result<()> {
    host(context, "check_object_privilege", json!({"oid": oid(knowledge)?, "privilege": "usage"}))?;
    let fields = updated_fields(knowledge, replacements)?;
    let mut updated = knowledge.clone();
    updated["fields"] = Value::Array(fields.clone());
    host(context, "alter_object", json!({"oid": oid(knowledge)?, "format_version": 1, "fields": fields, "dependencies": knowledge.get("dependencies").cloned().unwrap_or_else(|| json!([])), "restore_sql": knowledge_restore_sql(&updated)?}))?;
    Ok(())
}

fn alter_knowledge_mode(context: *const CommandContext, name: &str, mode: &str) -> amphi_sdk::Result<()> {
    if !matches!(mode, "FULL" | "INCREMENTAL") { return Err(error("22023", "refresh mode must be FULL or INCREMENTAL")); }
    let knowledge = host(context, "find_object", json!({"extension": "amphi_slm", "kind": "knowledge", "schema": PUBLIC_SCHEMA, "name": name}))?;
    if knowledge.is_null() { return Err(error("42704", format!("SLM knowledge \"{name}\" is absent"))); }
    alter_knowledge_fields(context, &knowledge, &[("refresh_mode", json!(mode.to_ascii_lowercase()))])
}

fn alter_knowledge_schedule(context: *const CommandContext, name: &str, interval: &str) -> amphi_sdk::Result<()> {
    let knowledge = host(context, "find_object", json!({"extension": "amphi_slm", "kind": "knowledge", "schema": PUBLIC_SCHEMA, "name": name}))?;
    if knowledge.is_null() { return Err(error("42704", format!("SLM knowledge \"{name}\" is absent"))); }
    let every_us = parse_refresh_interval(interval)?;
    let schedule_name = refresh_schedule_name(name);
    host(context, "create_managed_schedule", json!({"managed_by": oid(&knowledge)?, "name": schedule_name, "every_us": every_us, "sql": format!("EXTENSION slm REFRESH KNOWLEDGE {name};")}))?;
    alter_knowledge_fields(context, &knowledge, &[("schedule_name", json!(refresh_schedule_name(name))), ("schedule_every_us", json!(every_us as i64)), ("schedule_state", json!("enabled"))])
}

fn alter_knowledge_schedule_state(context: *const CommandContext, name: &str, enabled: bool) -> amphi_sdk::Result<()> {
    let knowledge = host(context, "find_object", json!({"extension": "amphi_slm", "kind": "knowledge", "schema": PUBLIC_SCHEMA, "name": name}))?;
    if knowledge.is_null() { return Err(error("42704", format!("SLM knowledge \"{name}\" is absent"))); }
    let schedule_name = field_text(&knowledge, "schedule_name").filter(|value| !value.is_empty()).ok_or_else(|| error("55000", "SLM knowledge has no refresh schedule"))?;
    host(context, "alter_managed_schedule", json!({"managed_by": oid(&knowledge)?, "name": schedule_name, "enabled": enabled}))?;
    alter_knowledge_fields(context, &knowledge, &[("schedule_state", json!(if enabled { "enabled" } else { "disabled" }))])
}

fn model_store_root() -> amphi_sdk::Result<PathBuf> {
    let value = std::env::var(MODEL_STORE_ENV).map_err(|_| {
        error(
            "53400",
            format!("SLM model store is not configured; set {MODEL_STORE_ENV}"),
        )
    })?;
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(error("22023", "SLM model store must be an absolute path"));
    }
    let metadata = std::fs::metadata(&path)
        .map_err(|value| error("58P01", format!("SLM model store is unavailable: {value}")))?;
    if !metadata.is_dir() {
        return Err(error("22023", "SLM model store is not a directory"));
    }
    std::fs::canonicalize(path).map_err(|value| {
        error(
            "58P01",
            format!("SLM model store cannot be resolved: {value}"),
        )
    })
}

fn resolve_artifact(uri: &str) -> amphi_sdk::Result<(PathBuf, PathBuf)> {
    if uri.is_empty()
        || uri.len() > 1024
        || Path::new(uri)
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(error(
            "22023",
            "SLM artifact must be a relative path without . or .. components",
        ));
    }
    let root = model_store_root()?;
    let artifact = std::fs::canonicalize(root.join(uri))
        .map_err(|value| error("58P01", format!("SLM artifact is unavailable: {value}")))?;
    if !artifact.starts_with(&root) {
        return Err(error(
            "42501",
            "SLM artifact escapes the configured model store",
        ));
    }
    if !std::fs::metadata(&artifact)
        .map_err(|value| error("58P01", format!("SLM artifact cannot be read: {value}")))?
        .is_file()
    {
        return Err(error("22023", "SLM artifact must be a regular file"));
    }
    Ok((
        artifact.clone(),
        PathBuf::from(format!("{}.manifest.json", artifact.display())),
    ))
}

fn sha256_file(path: &Path) -> amphi_sdk::Result<(String, u64)> {
    let mut file =
        File::open(path).map_err(|value| error("58P01", format!("open SLM artifact: {value}")))?;
    let mut digest = sha2::Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut size = 0_u64;
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|value| error("58030", format!("read SLM artifact: {value}")))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        size = size.saturating_add(count as u64);
    }
    Ok((format!("{:x}", digest.finalize()), size))
}

#[derive(serde::Deserialize)]
struct ModelManifest {
    manifest_version: u32,
    format: String,
    task: String,
    sha256: String,
    size_bytes: u64,
    tokenizer: String,
}

fn tokenize(command: &str) -> amphi_sdk::Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = command.chars().peekable();
    while let Some(character) = chars.next() {
        if quoted {
            if character == '\'' {
                if chars.peek() == Some(&'\'') {
                    current.push('\'');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                current.push(character);
            }
        } else if character == '\'' {
            quoted = true;
        } else if character.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
    }
    if quoted {
        return Err(error("42601", "unterminated quoted SLM command value"));
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Ok(tokens)
}

fn normalized(tokens: Vec<String>) -> Vec<String> {
    tokens
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            if index == 0
                || matches!(
                    value.to_ascii_uppercase().as_str(),
                    "REGISTER"
                        | "SOURCE"
                        | "RUNTIME"
                        | "SOCKET"
                        | "CHECK"
                        | "REFRESH"
                        | "KNOWLEDGE"
                        | "SOURCES"
                        | "MODE"
                        | "FULL"
                        | "INCREMENTAL"
                        | "EVERY"
                        | "DISABLE"
                        | "ENABLE"
                        | "CHUNK_SIZE"
                        | "OVERLAP"
                        | "ALTER"
                        | "DROP"
                        | "MODEL"
                        | "ARTIFACT"
                        | "QUERY"
                        | "FORMAT"
                        | "TASK"
                        | "PUBLISH"
                        | "VERSION"
                        | "SET"
                        | "ACTIVE"
                )
            {
                value.to_ascii_uppercase()
            } else {
                value
            }
        })
        .collect()
}

fn create_runtime(
    context: *const CommandContext,
    name: &str,
    socket: &str,
) -> amphi_sdk::Result<()> {
    if !valid_name(name) {
        return Err(error("42602", "invalid SLM runtime name"));
    }
    if !valid_socket(socket) {
        return Err(error(
            "22023",
            "SLM runtime socket must be an absolute local path",
        ));
    }
    let object = host(
        context,
        "create_object",
        json!({
            "kind": "runtime", "schema": PUBLIC_SCHEMA, "name": name, "format_version": 1,
            "restore_sql": format!("EXTENSION slm REGISTER RUNTIME {name} SOCKET '{socket}'"),
            "fields": [
                {"name": "transport", "value": "local_unix"},
                {"name": "socket", "value": socket},
                {"name": "protocol_version", "value": PROTOCOL_VERSION},
                {"name": "capabilities", "value": "[]"},
                {"name": "status", "value": "registered"},
                {"name": "last_error", "value": ""}
            ], "dependencies": []
        }),
    )?;
    host(
        context,
        "set_object_comment",
        json!({"oid": oid(&object)?, "comment": "SLM local worker runtime"}),
    )?;
    host(
        context,
        "set_object_tag",
        json!({"oid": oid(&object)?, "key": "slm", "value": "runtime"}),
    )?;
    Ok(())
}

fn find_runtime(context: *const CommandContext, name: &str) -> amphi_sdk::Result<Value> {
    let object = host(
        context,
        "find_object",
        json!({"extension": "amphi_slm", "kind": "runtime", "schema": PUBLIC_SCHEMA, "name": name}),
    )?;
    if object.is_null() {
        return Err(error("42704", format!("SLM runtime \"{name}\" is absent")));
    }
    Ok(object)
}

fn updated_fields(object: &Value, replacements: &[(&str, Value)]) -> amphi_sdk::Result<Vec<Value>> {
    let Some(fields) = object.get("fields").and_then(Value::as_array) else {
        return Err(error("XX000", "SLM runtime fields are unavailable"));
    };
    Ok(fields
        .iter()
        .map(|field| {
            let name = field
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            replacements
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| json!({"name": name, "value": value}))
                .unwrap_or_else(|| field.clone())
        })
        .collect())
}

fn check_runtime(context: *const CommandContext, name: &str) -> amphi_sdk::Result<()> {
    let object = find_runtime(context, name)?;
    let socket = field_text(&object, "socket")
        .ok_or_else(|| error("XX000", "SLM runtime socket is unavailable"))?;
    let mut stream = UnixStream::connect(&socket)
        .map_err(|value| error("08001", format!("SLM runtime is unavailable: {value}")))?;
    stream
        .set_read_timeout(Some(CHECK_TIMEOUT))
        .map_err(|value| error("08001", format!("configure SLM health timeout: {value}")))?;
    stream
        .set_write_timeout(Some(CHECK_TIMEOUT))
        .map_err(|value| error("08001", format!("configure SLM health timeout: {value}")))?;
    let response = send_request(
        &mut stream,
        &health_request(format!("slm-health-{}", oid(&object)?)),
    )
    .map_err(|value| error("08001", format!("SLM health request failed: {value}")))?;
    if !response.ok {
        return Err(error("58000", "SLM worker rejected health request"));
    }
    if response.protocol != PROTOCOL_VERSION {
        return Err(error("0A000", "SLM runtime protocol is incompatible"));
    }
    let result = response
        .result
        .ok_or_else(|| error("58000", "SLM health response has no result"))?;
    let capabilities = result
        .get("capabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| error("0A000", "SLM runtime did not advertise capabilities"))?;
    let missing = REQUIRED_RUNTIME_CAPABILITIES.iter().find(|required| {
        !capabilities
            .iter()
            .any(|value| value.as_str() == Some(**required))
    });
    if let Some(missing) = missing {
        return Err(error(
            "0A000",
            format!("SLM runtime is missing capability {missing}"),
        ));
    }
    let capability_json = serde_json::to_string(capabilities)
        .map_err(|_| error("XX000", "could not encode SLM capabilities"))?;
    let fields = updated_fields(
        &object,
        &[
            ("protocol_version", json!(response.protocol)),
            ("capabilities", json!(capability_json)),
            ("status", json!("ready")),
            ("last_error", json!("")),
        ],
    )?;
    host(
        context,
        "alter_object",
        json!({"oid": oid(&object)?, "format_version": 1, "fields": fields, "dependencies": object.get("dependencies").cloned().unwrap_or_else(|| json!([]))}),
    )?;
    Ok(())
}

fn alter_runtime(
    context: *const CommandContext,
    name: &str,
    socket: &str,
) -> amphi_sdk::Result<()> {
    if !valid_socket(socket) {
        return Err(error(
            "22023",
            "SLM runtime socket must be an absolute local path",
        ));
    }
    let object = find_runtime(context, name)?;
    let fields = updated_fields(
        &object,
        &[
            ("socket", json!(socket)),
            ("status", json!("registered")),
            ("last_error", json!("")),
        ],
    )?;
    host(
        context,
        "alter_object",
        json!({"oid": oid(&object)?, "format_version": 1, "fields": fields, "dependencies": object.get("dependencies").cloned().unwrap_or_else(|| json!([]))}),
    )?;
    Ok(())
}

fn drop_runtime(context: *const CommandContext, name: &str) -> amphi_sdk::Result<()> {
    let object = find_runtime(context, name)?;
    host(
        context,
        "check_object_privilege",
        json!({"oid": oid(&object)?, "privilege": "usage"}),
    )?;
    host(context, "drop_object", json!({"oid": oid(&object)?}))?;
    Ok(())
}

fn create_model(
    context: *const CommandContext,
    name: &str,
    runtime_name: &str,
    artifact_uri: &str,
    format: &str,
    task: &str,
) -> amphi_sdk::Result<()> {
    if !valid_name(name) || !valid_name(runtime_name) {
        return Err(error("42602", "invalid SLM model or runtime name"));
    }
    if !format.eq_ignore_ascii_case("GGUF") || !task.eq_ignore_ascii_case("GENERATION") {
        return Err(error(
            "0A000",
            "SLM MVP supports only GGUF GENERATION models",
        ));
    }
    let _ = model_store_root()?;
    let runtime = find_runtime(context, runtime_name)?;
    let object = host(
        context,
        "create_object",
        json!({
            "kind": "model", "schema": PUBLIC_SCHEMA, "name": name, "format_version": 1,
            "restore_sql": format!("EXTENSION slm REGISTER MODEL {name} RUNTIME {runtime_name} ARTIFACT '{}' FORMAT GGUF TASK GENERATION", artifact_uri.replace('\'', "''")),
            "fields": [
                {"name": "version", "value": 1},
                {"name": "runtime_name", "value": runtime_name},
                {"name": "artifact_uri", "value": artifact_uri},
                {"name": "format", "value": "GGUF"},
                {"name": "task", "value": "generation"},
                {"name": "status", "value": "registered"},
                {"name": "artifact_sha256", "value": ""},
                {"name": "artifact_size", "value": 0},
                {"name": "manifest_version", "value": 0},
                {"name": "published_version", "value": 0},
                {"name": "active_version", "value": 0}
            ],
            "dependencies": [oid(&runtime)?]
        }),
    )?;
    host(
        context,
        "set_object_comment",
        json!({"oid": oid(&object)?, "comment": "SLM model"}),
    )?;
    host(
        context,
        "set_object_tag",
        json!({"oid": oid(&object)?, "key": "slm", "value": "model"}),
    )?;
    Ok(())
}

fn find_model(context: *const CommandContext, name: &str) -> amphi_sdk::Result<Value> {
    let object = host(
        context,
        "find_object",
        json!({"extension": "amphi_slm", "kind": "model", "schema": PUBLIC_SCHEMA, "name": name}),
    )?;
    if object.is_null() {
        return Err(error("42704", format!("SLM model \"{name}\" is absent")));
    }
    Ok(object)
}

fn find_source(context: *const CommandContext, name: &str) -> amphi_sdk::Result<Value> {
    let object = host(
        context,
        "find_object",
        json!({"extension": "amphi_slm", "kind": "source", "schema": PUBLIC_SCHEMA, "name": name}),
    )?;
    if object.is_null() {
        return Err(error("42704", format!("SLM source \"{name}\" is absent")));
    }
    Ok(object)
}

fn create_source(
    context: *const CommandContext,
    name: &str,
    model_name: &str,
    query: &str,
) -> amphi_sdk::Result<()> {
    if !valid_name(name) || !valid_name(model_name) {
        return Err(error("42602", "invalid SLM source or model name"));
    }
    if query.trim().is_empty() || query.len() > SOURCE_MAX_QUERY_BYTES {
        return Err(error(
            "22023",
            format!("SLM source query must be between 1 and {SOURCE_MAX_QUERY_BYTES} bytes"),
        ));
    }
    let model = find_model(context, model_name)?;
    host(
        context,
        "check_object_privilege",
        json!({"oid": oid(&model)?, "privilege": "usage"}),
    )?;
    let object = host(
        context,
        "create_object",
        json!({
            "kind": "source", "schema": PUBLIC_SCHEMA, "name": name, "format_version": 1,
            "restore_sql": format!("EXTENSION slm REGISTER SOURCE {name} MODEL {model_name} QUERY '{}'", query.replace('\'', "''")),
            "fields": [
                {"name": "model_name", "value": model_name},
                {"name": "query", "value": query},
                {"name": "mode", "value": "snapshot"},
                {"name": "status", "value": "registered"},
                {"name": "snapshot_uri", "value": ""},
                {"name": "revision", "value": 0},
                {"name": "row_count", "value": 0},
                {"name": "content_sha256", "value": ""}
            ],
            "dependencies": [oid(&model)?]
        }),
    )?;
    host(
        context,
        "set_object_comment",
        json!({"oid": oid(&object)?, "comment": "SLM model data source"}),
    )?;
    host(
        context,
        "set_object_tag",
        json!({"oid": oid(&object)?, "key": "slm", "value": "source"}),
    )?;
    Ok(())
}

fn snapshot_path(
    model_name: &str,
    source_name: &str,
    revision: i64,
) -> amphi_sdk::Result<(String, PathBuf)> {
    let root = model_store_root()?;
    let uri = format!("sources/{model_name}/{source_name}/revision-{revision}.json");
    let path = root.join(&uri);
    if !path.starts_with(&root) {
        return Err(error(
            "42501",
            "SLM source snapshot escapes the model store",
        ));
    }
    Ok((uri, path))
}

fn refresh_source(context: *const CommandContext, name: &str) -> amphi_sdk::Result<()> {
    let source = find_source(context, name)?;
    let model_name = field_text(&source, "model_name")
        .ok_or_else(|| error("XX000", "SLM source model is absent"))?;
    let model = find_model(context, &model_name)?;
    host(
        context,
        "check_object_privilege",
        json!({"oid": oid(&model)?, "privilege": "usage"}),
    )?;
    host(
        context,
        "check_object_privilege",
        json!({"oid": oid(&source)?, "privilege": "usage"}),
    )?;
    let query =
        field_text(&source, "query").ok_or_else(|| error("XX000", "SLM source query is absent"))?;
    let result = host(
        context,
        "execute_read_query",
        json!({
            "sql": query,
            "max_rows": 10_000,
            "max_bytes": SOURCE_MAX_SNAPSHOT_BYTES
        }),
    )?;
    let columns = result
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| error("XX000", "SLM source query returned no columns"))?;
    let rows = result
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| error("XX000", "SLM source query returned no rows"))?;
    let revision = field_i64(&source, "revision")
        .unwrap_or(0)
        .saturating_add(1);
    let (uri, path) = snapshot_path(&model_name, name, revision)?;
    let payload = json!({
        "format_version": 1,
        "model": model_name,
        "source": name,
        "revision": revision,
        "query": query,
        "columns": columns,
        "rows": rows
    });
    let bytes = serde_json::to_vec(&payload).map_err(|value| {
        error(
            "XX000",
            format!("could not encode SLM source snapshot: {value}"),
        )
    })?;
    if bytes.len() as u64 > SOURCE_MAX_SNAPSHOT_BYTES {
        return Err(error(
            "54000",
            "SLM source snapshot exceeds the configured size limit",
        ));
    }
    let mut digest = sha2::Sha256::new();
    digest.update(&bytes);
    let hash = format!("{:x}", digest.finalize());
    let directory = path
        .parent()
        .ok_or_else(|| error("XX000", "SLM source snapshot has no parent directory"))?;
    fs::create_dir_all(directory).map_err(|value| {
        error(
            "58P01",
            format!("could not create SLM source snapshot directory: {value}"),
        )
    })?;
    let temporary = directory.join(format!(".revision-{revision}.tmp"));
    fs::write(&temporary, &bytes).map_err(|value| {
        error(
            "58030",
            format!("could not write SLM source snapshot: {value}"),
        )
    })?;
    fs::rename(&temporary, &path).map_err(|value| {
        error(
            "58030",
            format!("could not publish SLM source snapshot: {value}"),
        )
    })?;
    let fields = updated_fields(
        &source,
        &[
            ("status", json!("ready")),
            ("snapshot_uri", json!(uri)),
            ("revision", json!(revision)),
            ("row_count", json!(rows.len() as i64)),
            ("content_sha256", json!(hash)),
        ],
    )?;
    host(
        context,
        "alter_object",
        json!({"oid": oid(&source)?, "format_version": 1, "fields": fields, "dependencies": source.get("dependencies").cloned().unwrap_or_else(|| json!([]))}),
    )?;
    Ok(())
}

fn create_knowledge(
    context: *const CommandContext,
    name: &str,
    model_name: &str,
    source_names: &[String],
    chunk_size: &str,
    overlap: &str,
) -> amphi_sdk::Result<()> {
    if !valid_name(name) || !valid_name(model_name) || source_names.is_empty() {
        return Err(error("42602", "invalid SLM knowledge, model or source name"));
    }
    if source_names.iter().any(|source| !valid_name(source)) {
        return Err(error("42602", "invalid SLM knowledge source name"));
    }
    let chunk_size = chunk_size
        .parse::<usize>()
        .map_err(|_| error("22023", "SLM knowledge CHUNK_SIZE must be an integer"))?;
    let overlap = overlap
        .parse::<usize>()
        .map_err(|_| error("22023", "SLM knowledge OVERLAP must be an integer"))?;
    if !(1..=KNOWLEDGE_MAX_CHUNK_SIZE).contains(&chunk_size)
        || overlap > KNOWLEDGE_MAX_OVERLAP
        || overlap >= chunk_size
    {
        return Err(error("22023", format!(
            "SLM knowledge requires CHUNK_SIZE 1..{KNOWLEDGE_MAX_CHUNK_SIZE}, OVERLAP 0..{KNOWLEDGE_MAX_OVERLAP}, and OVERLAP < CHUNK_SIZE"
        )));
    }
    let model = find_model(context, model_name)?;
    let sources = source_names.iter().map(|source_name| find_source(context, source_name)).collect::<amphi_sdk::Result<Vec<_>>>()?;
    if sources.iter().any(|source| field_text(source, "model_name").as_deref() != Some(model_name)) {
        return Err(error("42704", "SLM source is not attached to the requested model"));
    }
    host(context, "check_object_privilege", json!({"oid": oid(&model)?, "privilege": "usage"}))?;
    let source_sql = if source_names.len() == 1 { format!("SOURCE {}", source_names[0]) } else { format!("SOURCES {}", source_names.join(",")) };
    let source_oids = sources.iter().map(oid).collect::<amphi_sdk::Result<Vec<_>>>()?;
    let object = host(context, "create_object", json!({
        "kind": "knowledge", "schema": PUBLIC_SCHEMA, "name": name, "format_version": 1,
        "restore_sql": format!("EXTENSION slm REGISTER KNOWLEDGE {name} MODEL {model_name} {source_sql} CHUNK_SIZE {chunk_size} OVERLAP {overlap}"),
        "fields": [
            {"name": "model_name", "value": model_name}, {"name": "source_name", "value": source_names[0]},
            {"name": "source_names", "value": serde_json::to_string(source_names).map_err(|_| error("XX000", "could not encode SLM knowledge sources"))?},
            {"name": "chunk_size", "value": chunk_size as i64}, {"name": "overlap", "value": overlap as i64},
            {"name": "refresh_mode", "value": "full"}, {"name": "schedule_name", "value": ""}, {"name": "schedule_every_us", "value": 0}, {"name": "schedule_state", "value": ""},
            {"name": "status", "value": "registered"}, {"name": "snapshot_uri", "value": ""},
            {"name": "source_revision", "value": 0}, {"name": "revision", "value": 0},
            {"name": "chunk_count", "value": 0}, {"name": "content_sha256", "value": ""}
        ],
        "dependencies": std::iter::once(oid(&model)?).chain(source_oids).collect::<Vec<_>>()
    }))?;
    host(context, "set_object_comment", json!({"oid": oid(&object)?, "comment": "SLM knowledge index"}))?;
    host(context, "set_object_tag", json!({"oid": oid(&object)?, "key": "slm", "value": "knowledge"}))?;
    Ok(())
}

fn knowledge_snapshot_path(model_name: &str, knowledge_name: &str, revision: i64) -> amphi_sdk::Result<(String, PathBuf)> {
    let root = model_store_root()?;
    let uri = format!("knowledge/{model_name}/{knowledge_name}/revision-{revision}.json");
    let path = root.join(&uri);
    if !path.starts_with(&root) { return Err(error("42501", "SLM knowledge snapshot escapes the model store")); }
    Ok((uri, path))
}

fn snapshot_text(snapshot: &Value) -> amphi_sdk::Result<String> {
    let columns = snapshot.get("columns").and_then(Value::as_array)
        .ok_or_else(|| error("XX000", "SLM source snapshot has no columns"))?;
    let rows = snapshot.get("rows").and_then(Value::as_array)
        .ok_or_else(|| error("XX000", "SLM source snapshot has no rows"))?;
    let mut text = String::new();
    for row in rows {
        let values = row.as_array().ok_or_else(|| error("XX000", "SLM source snapshot has an invalid row"))?;
        for (column, value) in columns.iter().zip(values) {
            let column = column.as_str().unwrap_or("column");
            let value = match value { Value::Null => "NULL".to_owned(), Value::String(value) => value.clone(), value => value.to_string() };
            text.push_str(column); text.push_str(": "); text.push_str(&value); text.push('\n');
        }
        text.push('\n');
    }
    Ok(text)
}

fn knowledge_source_names(knowledge: &Value) -> amphi_sdk::Result<Vec<String>> {
    if let Some(encoded) = field_text(knowledge, "source_names") {
        let names = serde_json::from_str::<Vec<String>>(&encoded)
            .map_err(|value| error("XX000", format!("invalid SLM knowledge source list: {value}")))?;
        if !names.is_empty() {
            return Ok(names);
        }
    }
    field_text(knowledge, "source_name")
        .map(|name| vec![name])
        .ok_or_else(|| error("XX000", "SLM knowledge source is absent"))
}

fn ensure_knowledge_current(knowledge: &Value) -> amphi_sdk::Result<()> {
    let source_names = knowledge_source_names(knowledge)?;
    let mut revisions = Vec::new();
    for source_name in source_names {
        let source = function_host(
            "find_extension_object",
            json!({"extension": "amphi_slm", "kind": "source", "schema": PUBLIC_SCHEMA, "name": source_name}),
        )?;
        if source.is_null() {
            return Err(error("42704", "SLM knowledge source is absent"));
        }
        if field_text(&source, "status").as_deref() != Some("ready") {
            return Err(error("55000", "SLM knowledge source is not ready"));
        }
        revisions.push(json!({
            "source": source_name,
            "revision": field_i64(&source, "revision").unwrap_or(0)
        }));
    }
    let current = serde_json::to_string(&revisions)
        .map_err(|value| error("XX000", format!("could not encode SLM source revisions: {value}")))?;
    if field_text(knowledge, "source_revision").as_deref() != Some(current.as_str()) {
        return Err(error(
            "55000",
            "SLM knowledge snapshot is stale; refresh the knowledge object",
        ));
    }
    Ok(())
}

fn worker_call(socket: &str, request: amphi_slm_protocol::WorkerRequest) -> amphi_sdk::Result<Value> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|value| error("08001", format!("SLM runtime is unavailable: {value}")))?;
    stream
        .set_read_timeout(Some(GENERATE_TIMEOUT))
        .map_err(|value| error("08001", format!("configure SLM request timeout: {value}")))?;
    stream
        .set_write_timeout(Some(GENERATE_TIMEOUT))
        .map_err(|value| error("08001", format!("configure SLM request timeout: {value}")))?;
    let response = send_request(&mut stream, &request)
        .map_err(|value| error("08001", format!("SLM request failed: {value}")))?;
    if response.request_id != request.request_id || response.protocol != PROTOCOL_VERSION {
        return Err(error("0A000", "SLM runtime protocol is incompatible"));
    }
    if !response.ok {
        return Err(error(
            "58000",
            response.error.map(|value| value.message).unwrap_or_else(|| "SLM runtime rejected the request".into()),
        ));
    }
    response.result.ok_or_else(|| error("58000", "SLM runtime response has no result"))
}

fn knowledge_text_chunks(
    text: &str,
    chunk_size: usize,
    overlap: usize,
) -> amphi_sdk::Result<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let step = chunk_size - overlap;
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let end = (start + chunk_size).min(chars.len());
        let value: String = chars[start..end].iter().collect();
        if !value.trim().is_empty() {
            chunks.push(value);
        }
        if end == chars.len() {
            break;
        }
        start += step;
    }
    if chunks.is_empty() {
        return Err(error("22023", "SLM knowledge source produced no text chunks"));
    }
    Ok(chunks)
}

fn refresh_knowledge(context: *const CommandContext, name: &str) -> amphi_sdk::Result<()> {
    let knowledge = host(context, "find_object", json!({"extension": "amphi_slm", "kind": "knowledge", "schema": PUBLIC_SCHEMA, "name": name}))?;
    if knowledge.is_null() { return Err(error("42704", format!("SLM knowledge \"{name}\" is absent"))); }
    let model_name = field_text(&knowledge, "model_name").ok_or_else(|| error("XX000", "SLM knowledge model is absent"))?;
    let source_names = knowledge_source_names(&knowledge)?;
    let model = find_model(context, &model_name)?;
    host(context, "check_object_privilege", json!({"oid": oid(&model)?, "privilege": "usage"}))?;
    host(context, "check_object_privilege", json!({"oid": oid(&knowledge)?, "privilege": "usage"}))?;
    let mut source_revisions = Vec::new();
    let mut source_texts = Vec::new();
    for source_name in &source_names {
        let source = find_source(context, source_name)?;
        host(context, "check_object_privilege", json!({"oid": oid(&source)?, "privilege": "usage"}))?;
        if field_text(&source, "status").as_deref() != Some("ready") { return Err(error("55000", format!("SLM knowledge source \"{source_name}\" has no ready snapshot"))); }
        let source_uri = field_text(&source, "snapshot_uri").ok_or_else(|| error("55000", format!("SLM knowledge source \"{source_name}\" has no snapshot")))?;
        let source_bytes = fs::read(resolve_store_file(&source_uri)?).map_err(|value| error("58P01", format!("could not read SLM source snapshot: {value}")))?;
        let source_snapshot: Value = serde_json::from_slice(&source_bytes).map_err(|value| error("XX000", format!("invalid SLM source snapshot: {value}")))?;
        let revision = field_i64(&source, "revision").unwrap_or(0);
        source_texts.push((source_name.clone(), revision, format!("Source {source_name}:\n{}", snapshot_text(&source_snapshot)?)));
        source_revisions.push(json!({"source": source_name, "revision": revision}));
    }
    let source_revision_value = serde_json::to_string(&source_revisions)
        .map_err(|value| error("XX000", format!("could not encode SLM source revisions: {value}")))?;
    if field_text(&knowledge, "status").as_deref() == Some("ready")
        && field_text(&knowledge, "source_revision").as_deref() == Some(source_revision_value.as_str())
        && field_text(&knowledge, "snapshot_uri").is_some_and(|value| !value.is_empty())
    {
        return Ok(());
    }
    let chunk_size = field_i64(&knowledge, "chunk_size").and_then(|v| usize::try_from(v).ok()).ok_or_else(|| error("XX000", "SLM knowledge chunk size is absent"))?;
    let overlap = field_i64(&knowledge, "overlap").and_then(|v| usize::try_from(v).ok()).ok_or_else(|| error("XX000", "SLM knowledge overlap is absent"))?;
    let incremental = field_text(&knowledge, "refresh_mode").as_deref() == Some("incremental");
    let previous = if incremental {
        field_text(&knowledge, "snapshot_uri")
            .filter(|value| !value.is_empty())
            .and_then(|uri| fs::read(resolve_store_file(&uri).ok()?).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    } else {
        None
    };
    let previous_chunks = previous.as_ref().and_then(|snapshot| snapshot.get("chunks")).and_then(Value::as_array);
    let previous_revisions = previous.as_ref().and_then(|snapshot| snapshot.get("source_revisions")).and_then(Value::as_array);
    let can_reuse = previous_chunks.is_some_and(|chunks| chunks.iter().all(|chunk| chunk.get("source").and_then(Value::as_str).is_some()))
        && previous_revisions.is_some();
    let mut chunks = Vec::new();
    let mut pending = Vec::new();
    for (source_name, revision, text) in source_texts {
        let unchanged = can_reuse && previous_revisions.is_some_and(|revisions| {
            revisions.iter().any(|value| {
                value.get("source").and_then(Value::as_str) == Some(source_name.as_str())
                    && value.get("revision").and_then(Value::as_i64) == Some(revision)
            })
        });
        if unchanged {
            let reused = previous_chunks.unwrap().iter().filter(|chunk| chunk.get("source").and_then(Value::as_str) == Some(source_name.as_str())).cloned().collect::<Vec<_>>();
            if !reused.is_empty() {
                chunks.extend(reused);
                continue;
            }
        }
        for text in knowledge_text_chunks(&text, chunk_size, overlap)? {
            pending.push((source_name.clone(), text));
        }
    }
    if chunks.is_empty() && pending.is_empty() {
        return Err(error("22023", "SLM knowledge produced no text chunks"));
    }
    let runtime_name = field_text(&model, "runtime_name").ok_or_else(|| error("XX000", "SLM model runtime is absent"))?;
    let runtime = find_runtime(context, &runtime_name)?;
    let socket = field_text(&runtime, "socket").ok_or_else(|| error("XX000", "SLM runtime socket is absent"))?;
    let version = field_i64(&model, "active_version").and_then(|value| u32::try_from(value).ok()).filter(|value| *value > 0).ok_or_else(|| error("55000", "SLM model has no active version"))?;
    let artifact_uri = field_text(&model, "artifact_uri").ok_or_else(|| error("XX000", "SLM model artifact is absent"))?;
    let sha256 = field_text(&model, "artifact_sha256").ok_or_else(|| error("XX000", "SLM model hash is absent"))?;
    let pending_texts = pending.iter().map(|(_, text)| text.clone()).collect::<Vec<_>>();
    let vectors = if pending_texts.is_empty() {
        Vec::new()
    } else {
        let embedding = worker_call(&socket, amphi_slm_protocol::WorkerRequest {
        protocol: PROTOCOL_VERSION,
        request_id: format!("slm-knowledge-embed-{}-{}", oid(&knowledge)?, field_i64(&knowledge, "revision").unwrap_or(0).saturating_add(1)),
        operation: "embed".into(),
        model: Some(amphi_slm_protocol::ModelReference { oid: oid(&model)?, version, artifact_uri, sha256 }),
        payload: json!({"texts": &pending_texts}),
        })?;
        embedding.get("vectors").and_then(Value::as_array).cloned().ok_or_else(|| error("58000", "SLM embedding response has no vectors"))?
    };
    if vectors.len() != pending.len() { return Err(error("58000", "SLM embedding count does not match knowledge chunks")); }
    for ((source_name, text), vector) in pending.iter().zip(vectors.iter()) {
        let bucket = knowledge_bucket(vector)?;
        chunks.push(json!({"source": source_name, "text": text, "vector": vector, "bucket": bucket}));
    }
    for (index, chunk) in chunks.iter_mut().enumerate() {
        chunk["id"] = json!(index + 1);
    }
    let revision = field_i64(&knowledge, "revision").unwrap_or(0).saturating_add(1);
    let (uri, path) = knowledge_snapshot_path(&model_name, name, revision)?;
    let payload = json!({"format_version": 1, "model": model_name, "knowledge": name, "revision": revision, "sources": source_names, "source_revisions": source_revisions, "chunk_size": chunk_size, "overlap": overlap, "index": {"algorithm": "lsh-sign", "bits": KNOWLEDGE_LSH_BITS}, "chunks": chunks});
    let bytes = serde_json::to_vec(&payload).map_err(|value| error("XX000", format!("could not encode SLM knowledge snapshot: {value}")))?;
    if bytes.len() as u64 > SOURCE_MAX_SNAPSHOT_BYTES { return Err(error("54000", "SLM knowledge snapshot exceeds the configured size limit")); }
    let mut digest = sha2::Sha256::new(); digest.update(&bytes); let hash = format!("{:x}", digest.finalize());
    let directory = path.parent().ok_or_else(|| error("XX000", "SLM knowledge snapshot has no parent directory"))?;
    fs::create_dir_all(directory).map_err(|value| error("58P01", format!("could not create SLM knowledge snapshot directory: {value}")))?;
    let temporary = directory.join(format!(".revision-{revision}.tmp"));
    fs::write(&temporary, &bytes).map_err(|value| error("58030", format!("could not write SLM knowledge snapshot: {value}")))?;
    fs::rename(&temporary, &path).map_err(|value| error("58030", format!("could not publish SLM knowledge snapshot: {value}")))?;
    let chunk_count = payload.get("chunks").and_then(Value::as_array).map_or(0, Vec::len) as i64;
    let fields = updated_fields(&knowledge, &[("status", json!("ready")), ("snapshot_uri", json!(uri)), ("source_revision", json!(source_revision_value)), ("revision", json!(revision)), ("chunk_count", json!(chunk_count)), ("content_sha256", json!(hash))])?;
    host(context, "alter_object", json!({"oid": oid(&knowledge)?, "format_version": 1, "fields": fields, "dependencies": knowledge.get("dependencies").cloned().unwrap_or_else(|| json!([]))}))?;
    Ok(())
}

fn check_model(context: *const CommandContext, name: &str) -> amphi_sdk::Result<()> {
    let object = host(
        context,
        "find_object",
        json!({"extension": "amphi_slm", "kind": "model", "schema": PUBLIC_SCHEMA, "name": name}),
    )?;
    if object.is_null() {
        return Err(error("42704", format!("SLM model \"{name}\" is absent")));
    }
    host(
        context,
        "check_object_privilege",
        json!({"oid": oid(&object)?, "privilege": "usage"}),
    )?;
    let runtime_name = field_text(&object, "runtime_name")
        .ok_or_else(|| error("XX000", "SLM model runtime is absent"))?;
    let runtime = find_runtime(context, &runtime_name)?;
    check_runtime(context, &runtime_name)?;
    let socket = field_text(&runtime, "socket")
        .ok_or_else(|| error("XX000", "SLM runtime socket is absent"))?;
    let artifact_uri = field_text(&object, "artifact_uri")
        .ok_or_else(|| error("XX000", "SLM model artifact is absent"))?;
    let (artifact, manifest_path) = resolve_artifact(&artifact_uri)?;
    let manifest_bytes = std::fs::read(&manifest_path).map_err(|value| {
        error(
            "58P01",
            format!("SLM model manifest is unavailable: {value}"),
        )
    })?;
    let manifest: ModelManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|value| error("22023", format!("invalid SLM model manifest: {value}")))?;
    if manifest.manifest_version == 0
        || !manifest.format.eq_ignore_ascii_case("GGUF")
        || !manifest.task.eq_ignore_ascii_case("GENERATION")
        || manifest.tokenizer.trim().is_empty()
        || manifest.sha256.len() != 64
        || !manifest.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(error("22023", "SLM model manifest is incompatible"));
    }
    let (actual_hash, actual_size) = sha256_file(&artifact)?;
    if actual_hash != manifest.sha256 || actual_size != manifest.size_bytes {
        return Err(error(
            "22023",
            "SLM model artifact hash or size does not match manifest",
        ));
    }
    let model = amphi_slm_protocol::ModelReference {
        oid: oid(&object)?,
        version: 1,
        artifact_uri: artifact_uri.clone(),
        sha256: actual_hash.clone(),
    };
    for operation in ["load", "unload"] {
        let mut stream = UnixStream::connect(&socket)
            .map_err(|value| error("08001", format!("SLM runtime is unavailable: {value}")))?;
        let request = amphi_slm_protocol::WorkerRequest {
            protocol: PROTOCOL_VERSION,
            request_id: format!("model-check-{}-{operation}", oid(&object)?),
            operation: operation.into(),
            model: Some(model.clone()),
            payload: json!({}),
        };
        let response = send_request(&mut stream, &request)
            .map_err(|value| error("08001", format!("SLM model check failed: {value}")))?;
        if !response.ok || response.request_id != request.request_id {
            return Err(error("0A000", "SLM worker rejected model load/unload"));
        }
    }
    let fields = updated_fields(
        &object,
        &[
            ("status", json!("ready")),
            ("artifact_sha256", json!(actual_hash)),
            ("artifact_size", json!(actual_size as i64)),
            ("manifest_version", json!(manifest.manifest_version as i64)),
        ],
    )?;
    host(
        context,
        "alter_object",
        json!({"oid": oid(&object)?, "format_version": 1, "fields": fields, "dependencies": object.get("dependencies").cloned().unwrap_or_else(|| json!([]))}),
    )?;
    Ok(())
}

fn drop_model(context: *const CommandContext, name: &str) -> amphi_sdk::Result<()> {
    let object = host(
        context,
        "find_object",
        json!({"extension": "amphi_slm", "kind": "model", "schema": PUBLIC_SCHEMA, "name": name}),
    )?;
    if object.is_null() {
        return Err(error("42704", format!("SLM model \"{name}\" is absent")));
    }
    host(
        context,
        "check_object_privilege",
        json!({"oid": oid(&object)?, "privilege": "usage"}),
    )?;
    host(context, "drop_object", json!({"oid": oid(&object)?}))?;
    Ok(())
}

fn set_model_version(
    context: *const CommandContext,
    name: &str,
    version: &str,
    active: bool,
) -> amphi_sdk::Result<()> {
    let version = version
        .parse::<i64>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| error("22023", "SLM model version must be positive"))?;
    let object = host(
        context,
        "find_object",
        json!({"extension": "amphi_slm", "kind": "model", "schema": PUBLIC_SCHEMA, "name": name}),
    )?;
    if object.is_null() {
        return Err(error("42704", format!("SLM model \"{name}\" is absent")));
    }
    host(
        context,
        "check_object_privilege",
        json!({"oid": oid(&object)?, "privilege": "usage"}),
    )?;
    if field_i64(&object, "version") != Some(version) {
        return Err(error("42704", "SLM model version is absent"));
    }
    if active && field_i64(&object, "published_version") != Some(version) {
        return Err(error(
            "55000",
            "only a published SLM model version can become active",
        ));
    }
    let fields = updated_fields(
        &object,
        &[(
            if active {
                "active_version"
            } else {
                "published_version"
            },
            json!(version),
        )],
    )?;
    host(
        context,
        "alter_object",
        json!({"oid": oid(&object)?, "format_version": 1, "fields": fields, "dependencies": object.get("dependencies").cloned().unwrap_or_else(|| json!([]))}),
    )?;
    Ok(())
}

fn resolve_store_file(uri: &str) -> amphi_sdk::Result<PathBuf> {
    if uri.is_empty()
        || uri.len() > 1024
        || Path::new(uri)
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(error(
            "22023",
            "SLM source snapshot must be a relative path without . or .. components",
        ));
    }
    let root = model_store_root()?;
    let path = std::fs::canonicalize(root.join(uri)).map_err(|value| {
        error(
            "58P01",
            format!("SLM source snapshot is unavailable: {value}"),
        )
    })?;
    if !path.starts_with(&root) {
        return Err(error(
            "42501",
            "SLM source snapshot escapes the configured model store",
        ));
    }
    if !std::fs::metadata(&path)
        .map_err(|value| {
            error(
                "58P01",
                format!("SLM source snapshot cannot be read: {value}"),
            )
        })?
        .is_file()
    {
        return Err(error("22023", "SLM source snapshot must be a regular file"));
    }
    Ok(path)
}

fn source_context(model: &str, source_name: &str) -> amphi_sdk::Result<(String, Value)> {
    let source = function_host(
        "find_extension_object",
        json!({"extension": "amphi_slm", "kind": "source", "schema": PUBLIC_SCHEMA, "name": source_name}),
    )?;
    if source.is_null() {
        return Err(error(
            "42704",
            format!("SLM source \"{source_name}\" is absent"),
        ));
    }
    if field_text(&source, "model_name").as_deref() != Some(model) {
        return Err(error(
            "42704",
            format!("SLM source \"{source_name}\" is not attached to model \"{model}\""),
        ));
    }
    function_host(
        "check_object_privilege",
        json!({"oid": oid(&source)?, "privilege": "usage"}),
    )?;
    if field_text(&source, "status").as_deref() != Some("ready") {
        return Err(error("55000", "SLM source has no ready snapshot"));
    }
    let uri = field_text(&source, "snapshot_uri")
        .ok_or_else(|| error("55000", "SLM source has no snapshot"))?;
    let path = resolve_store_file(&uri)?;
    let bytes = std::fs::read(&path).map_err(|value| {
        error(
            "58P01",
            format!("could not read SLM source snapshot: {value}"),
        )
    })?;
    let mut digest = sha2::Sha256::new();
    digest.update(&bytes);
    let actual_hash = format!("{:x}", digest.finalize());
    if field_text(&source, "content_sha256").as_deref() != Some(actual_hash.as_str()) {
        return Err(error(
            "XX000",
            "SLM source snapshot hash does not match its catalog entry",
        ));
    }
    let snapshot: Value = serde_json::from_slice(&bytes)
        .map_err(|value| error("XX000", format!("invalid SLM source snapshot: {value}")))?;
    let columns = snapshot
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| error("XX000", "SLM source snapshot has no columns"))?;
    let rows = snapshot
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| error("XX000", "SLM source snapshot has no rows"))?;
    let mut encoded = format!(
        "Source columns: {}\n",
        columns
            .iter()
            .map(|value| value.as_str().unwrap_or("column"))
            .collect::<Vec<_>>()
            .join(" | ")
    );
    for (index, row) in rows.iter().enumerate() {
        let values = row
            .as_array()
            .ok_or_else(|| error("XX000", "SLM source snapshot has an invalid row"))?;
        let fields = columns
            .iter()
            .zip(values.iter())
            .map(|(column, value)| {
                let column = column.as_str().unwrap_or("column");
                let value = value.as_str().unwrap_or("NULL");
                format!("{column}={value}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        encoded.push_str(&format!("Row {}: {fields}\n", index + 1));
    }
    if encoded.len() > ASK_MAX_CONTEXT_BYTES {
        return Err(error(
            "54000",
            "SLM source snapshot is too large for one ask; narrow the source query",
        ));
    }
    let revision = field_i64(&source, "revision").unwrap_or(0);
    Ok((
        format!(
            "The following is an Amphi source snapshot named {source_name}, revision {revision}. Use only this data when it is relevant.\n{encoded}\n\nUser question:\n"
        ),
        json!({"source": source_name, "revision": revision}),
    ))
}

fn knowledge_terms(value: &str) -> Vec<String> {
    value
        .split(|character: char| !character.is_alphanumeric())
        .filter(|term| term.len() > 1)
        .map(|term| term.to_ascii_lowercase())
        .collect()
}

fn knowledge_bucket(vector: &Value) -> amphi_sdk::Result<u16> {
    let values = vector
        .as_array()
        .ok_or_else(|| error("XX000", "knowledge vector must be an array"))?;
    if values.is_empty() {
        return Err(error("XX000", "knowledge vector is empty"));
    }
    let mut bucket = 0_u16;
    for bit in 0..KNOWLEDGE_LSH_BITS {
        let index = (bit * 13) % values.len();
        let value = values[index]
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| error("XX000", "knowledge vector contains a non-finite value"))?;
        if value >= 0.0 {
            bucket |= 1 << bit;
        }
    }
    Ok(bucket)
}

fn bucket_distance(left: u16, right: u16) -> u32 {
    (left ^ right).count_ones()
}

fn knowledge_context(
    model: &str,
    knowledge_name: &str,
    question: &str,
    options: &Value,
    socket: &str,
    model_reference: &amphi_slm_protocol::ModelReference,
) -> amphi_sdk::Result<(String, Value)> {
    let knowledge = function_host("find_extension_object", json!({"extension": "amphi_slm", "kind": "knowledge", "schema": PUBLIC_SCHEMA, "name": knowledge_name}))?;
    if knowledge.is_null() { return Err(error("42704", format!("SLM knowledge \"{knowledge_name}\" is absent"))); }
    if field_text(&knowledge, "model_name").as_deref() != Some(model) { return Err(error("42704", format!("SLM knowledge \"{knowledge_name}\" is not attached to model \"{model}\""))); }
    function_host("check_object_privilege", json!({"oid": oid(&knowledge)?, "privilege": "usage"}))?;
    if field_text(&knowledge, "status").as_deref() != Some("ready") { return Err(error("55000", "SLM knowledge has no ready snapshot")); }
    ensure_knowledge_current(&knowledge)?;
    let uri = field_text(&knowledge, "snapshot_uri").ok_or_else(|| error("55000", "SLM knowledge has no snapshot"))?;
    let bytes = fs::read(resolve_store_file(&uri)?).map_err(|value| error("58P01", format!("could not read SLM knowledge snapshot: {value}")))?;
    let mut digest = sha2::Sha256::new(); digest.update(&bytes); let actual_hash = format!("{:x}", digest.finalize());
    if field_text(&knowledge, "content_sha256").as_deref() != Some(actual_hash.as_str()) { return Err(error("XX000", "SLM knowledge snapshot hash does not match its catalog entry")); }
    let snapshot: Value = serde_json::from_slice(&bytes).map_err(|value| error("XX000", format!("invalid SLM knowledge snapshot: {value}")))?;
    let chunks = snapshot.get("chunks").and_then(Value::as_array).ok_or_else(|| error("XX000", "SLM knowledge snapshot has no chunks"))?;
    let top_k = options.get("top_k").map_or(Ok(4_usize), |value| {
        let top_k = value.as_u64().and_then(|value| usize::try_from(value).ok()).ok_or_else(|| error("22023", "SLM knowledge top_k must be an integer"))?;
        if !(1..=16).contains(&top_k) { return Err(error("22023", "SLM knowledge top_k must be between 1 and 16")); }
        Ok(top_k)
    })?;
    let has_vectors = chunks.iter().all(|chunk| chunk.get("vector").and_then(Value::as_array).is_some());
    let mut ranked = if has_vectors {
        let embedding = worker_call(socket, amphi_slm_protocol::WorkerRequest {
            protocol: PROTOCOL_VERSION,
            request_id: format!("slm-knowledge-query-{}", oid(&knowledge)?),
            operation: "embed".into(),
            model: Some(model_reference.clone()),
            payload: json!({"texts": [question]}),
        })?;
        let query = embedding.get("vectors").and_then(Value::as_array).and_then(|vectors| vectors.first()).and_then(Value::as_array).ok_or_else(|| error("58000", "SLM query embedding has no vector"))?;
        let query_bucket = knowledge_bucket(&Value::Array(query.clone()))?;
        let has_lsh = chunks.iter().all(|chunk| chunk.get("bucket").and_then(Value::as_u64).is_some());
        let mut candidate_indices = if has_lsh {
            chunks.iter().enumerate().filter(|(_, chunk)| {
                chunk.get("bucket").and_then(Value::as_u64).is_some_and(|bucket| bucket_distance(bucket as u16, query_bucket) <= 1)
            }).map(|(index, _)| index).collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if candidate_indices.len() < top_k {
            candidate_indices = (0..chunks.len()).collect();
        }
        let query_values = query.iter().filter_map(Value::as_f64).collect::<Vec<_>>();
        candidate_indices.iter().map(|index| {
            let chunk = &chunks[*index];
            let values = chunk.get("vector").and_then(Value::as_array).ok_or_else(|| error("XX000", "knowledge chunk has no vector"))?.iter().filter_map(Value::as_f64).collect::<Vec<_>>();
            if values.len() != query.len() { return Err(error("XX000", "knowledge vector dimensions do not match query embedding")); }
            let dot = values.iter().zip(query_values.iter()).map(|(left, right)| left * right).sum::<f64>();
            let left_norm = values.iter().map(|value| value * value).sum::<f64>().sqrt();
            let right_norm = query_values.iter().map(|value| value * value).sum::<f64>().sqrt();
            let score = if left_norm > 0.0 && right_norm > 0.0 { dot / (left_norm * right_norm) } else { 0.0 };
            Ok((score, *index, chunk.get("text").and_then(Value::as_str).unwrap_or("")))
        }).collect::<amphi_sdk::Result<Vec<_>>>()?
    } else {
        let query_terms = knowledge_terms(question);
        chunks.iter().enumerate().map(|(index, chunk)| {
            let text = chunk.get("text").and_then(Value::as_str).unwrap_or("");
            let chunk_terms = knowledge_terms(text);
            let score = query_terms.iter().filter(|term| chunk_terms.iter().any(|candidate| candidate == *term)).count() as f64;
            Ok((score, index, text))
        }).collect::<amphi_sdk::Result<Vec<_>>>()?
    };
    ranked.sort_by(|left, right| right.0.total_cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    let mut selected = ranked.into_iter().filter(|(score, _, _)| *score > 0.0).take(top_k).collect::<Vec<_>>();
    if selected.is_empty() { selected = chunks.iter().enumerate().take(top_k).map(|(index, chunk)| (0.0, index, chunk.get("text").and_then(Value::as_str).unwrap_or(""))).collect(); }
    let mut encoded = format!("Knowledge chunks from {knowledge_name}, revision {} (selected {} of {}):\n", field_i64(&knowledge, "revision").unwrap_or(0), selected.len(), chunks.len());
    for (_, index, text) in selected { encoded.push_str(&format!("Chunk {}:\n{text}\n---\n", index + 1)); }
    if encoded.len() > ASK_MAX_CONTEXT_BYTES { return Err(error("54000", "SLM knowledge snapshot is too large for one ask; reduce the source or chunk set")); }
    Ok((format!("Use only the following retrieved knowledge when relevant.\n{encoded}\nUser question:\n"), json!({"knowledge": knowledge_name, "revision": field_i64(&knowledge, "revision").unwrap_or(0)})))
}

fn ask_impl(model: Text, question: Text, options: Doc) -> amphi_sdk::Result<Doc> {
    if model.trim().is_empty() || model.len() > 63 {
        return Err(error("22023", "SLM model name is empty or too long"));
    }
    if question.is_empty() || question.len() > 64 * 1024 {
        return Err(error("54000", "SLM prompt exceeds the 64 KiB limit"));
    }
    function_host("check_cancel", json!({}))?;
    let model_object = function_host(
        "find_extension_object",
        json!({"extension": "amphi_slm", "kind": "model", "schema": PUBLIC_SCHEMA, "name": model}),
    )?;
    if model_object.is_null() {
        return Err(error("42704", format!("SLM model \"{model}\" is absent")));
    }
    let model_oid = oid(&model_object)?;
    function_host(
        "check_object_privilege",
        json!({"oid": model_oid, "privilege": "usage"}),
    )?;
    if field_text(&model_object, "status").as_deref() != Some("ready") {
        return Err(error("55000", "SLM model is not ready"));
    }
    let version = field_i64(&model_object, "active_version")
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| error("55000", "SLM model has no active version"))?;
    let runtime_name = field_text(&model_object, "runtime_name")
        .ok_or_else(|| error("XX000", "SLM model runtime is unavailable"))?;
    let artifact_uri = field_text(&model_object, "artifact_uri")
        .ok_or_else(|| error("XX000", "SLM model artifact is unavailable"))?;
    let sha256 = field_text(&model_object, "artifact_sha256")
        .ok_or_else(|| error("XX000", "SLM model hash is unavailable"))?;
    let runtime = function_host(
        "find_extension_object",
        json!({"extension": "amphi_slm", "kind": "runtime", "schema": PUBLIC_SCHEMA, "name": runtime_name}),
    )?;
    if runtime.is_null() {
        return Err(error("42704", "SLM model runtime is absent"));
    }
    let socket = field_text(&runtime, "socket")
        .ok_or_else(|| error("XX000", "SLM runtime socket is unavailable"))?;
    let model_reference = amphi_slm_protocol::ModelReference {
        oid: model_oid,
        version,
        artifact_uri: artifact_uri.clone(),
        sha256: sha256.clone(),
    };
    let (prompt, citation) = match (options.get("knowledge").and_then(Value::as_str), options.get("source").and_then(Value::as_str)) {
        (Some(knowledge), _) => { let (prefix, citation) = knowledge_context(&model, knowledge, &question, &options, &socket, &model_reference)?; (prefix + &question, citation) }
        (None, Some(source)) => { let (prefix, citation) = source_context(&model, source)?; (prefix + &question, citation) }
        (None, None) => (question.clone(), Value::Null),
    };
    let request_id = format!("slm-ask-{model_oid}-{version}");
    let request = amphi_slm_protocol::WorkerRequest {
        protocol: PROTOCOL_VERSION,
        request_id: request_id.clone(),
        operation: "generate".into(),
        model: Some(model_reference),
        payload: json!({"prompt": prompt, "options": options}),
    };
    let mut stream = UnixStream::connect(&socket)
        .map_err(|value| error("08001", format!("SLM runtime is unavailable: {value}")))?;
    stream
        .set_read_timeout(Some(GENERATE_TIMEOUT))
        .map_err(|value| error("08001", format!("configure SLM request timeout: {value}")))?;
    stream
        .set_write_timeout(Some(GENERATE_TIMEOUT))
        .map_err(|value| error("08001", format!("configure SLM request timeout: {value}")))?;
    let response = send_request(&mut stream, &request)
        .map_err(|value| error("08001", format!("SLM request failed: {value}")))?;
    if response.request_id != request_id || response.protocol != PROTOCOL_VERSION {
        return Err(error("0A000", "SLM runtime protocol is incompatible"));
    }
    if !response.ok {
        return Err(error(
            "58000",
            response
                .error
                .map(|value| value.message)
                .unwrap_or_else(|| "SLM worker rejected generation".into()),
        ));
    }
    let result = response.result.unwrap_or(Value::Null);
    let answer = result
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| error("58000", "SLM worker response has no text"))?;
    function_host("check_cancel", json!({}))?;
    Ok(json!({
        "answer": answer,
        "model": model,
        "version": version,
        "citations": if citation.is_null() { json!([]) } else { json!([citation]) },
        "usage": {
            "input_tokens": result.get("input_tokens").cloned().unwrap_or(json!(0)),
            "output_tokens": result.get("output_tokens").cloned().unwrap_or(json!(0))
        },
        "warnings": []
    }))
}

amphi_function!(
    ask_abi,
    pub fn ask(model: Text, question: Text, options: Doc) -> Doc {
        ask_impl(model, question, options)
    }
);

fn run(context: *const CommandContext, command: &str) -> amphi_sdk::Result<()> {
    let words = normalized(tokenize(command)?);
    match words.as_slice() {
        [register, runtime, name, socket_key, socket]
            if register == "REGISTER" && runtime == "RUNTIME" && socket_key == "SOCKET" =>
        {
            create_runtime(context, name, socket)
        }
        [check, runtime, name] if check == "CHECK" && runtime == "RUNTIME" => {
            check_runtime(context, name)
        }
        [alter, runtime, name, socket_key, socket]
            if alter == "ALTER" && runtime == "RUNTIME" && socket_key == "SOCKET" =>
        {
            alter_runtime(context, name, socket)
        }
        [drop, runtime, name] if drop == "DROP" && runtime == "RUNTIME" => {
            drop_runtime(context, name)
        }
        [
            register,
            model,
            name,
            runtime,
            runtime_name,
            artifact,
            uri,
            format,
            model_format,
            task,
            model_task,
        ] if register == "REGISTER"
            && model == "MODEL"
            && runtime == "RUNTIME"
            && artifact == "ARTIFACT"
            && format == "FORMAT"
            && task == "TASK" =>
        {
            create_model(context, name, runtime_name, uri, model_format, model_task)
        }
        [check, model, name] if check == "CHECK" && model == "MODEL" => check_model(context, name),
        [publish, model, name, version_key, version]
            if publish == "PUBLISH" && model == "MODEL" && version_key == "VERSION" =>
        {
            set_model_version(context, name, version, false)
        }
        [alter, model, name, set, active, version_key, version]
            if alter == "ALTER"
                && model == "MODEL"
                && set == "SET"
                && active == "ACTIVE"
                && version_key == "VERSION" =>
        {
            set_model_version(context, name, version, true)
        }
        [drop, model, name] if drop == "DROP" && model == "MODEL" => drop_model(context, name),
        [register, source, name, model, model_name, query, query_text]
            if register == "REGISTER"
                && source == "SOURCE"
                && model == "MODEL"
                && query == "QUERY" =>
        {
            create_source(context, name, model_name, query_text)
        }
        [refresh, source, name] if refresh == "REFRESH" && source == "SOURCE" => {
            refresh_source(context, name)
        }
        [alter, knowledge, name, set, refresh, mode, value]
            if alter == "ALTER" && knowledge == "KNOWLEDGE" && set == "SET"
                && refresh == "REFRESH" && mode == "MODE" =>
        {
            alter_knowledge_mode(context, name, value)
        }
        [alter, knowledge, name, set, refresh, every, interval]
            if alter == "ALTER" && knowledge == "KNOWLEDGE" && set == "SET"
                && refresh == "REFRESH" && every == "EVERY" =>
        {
            alter_knowledge_schedule(context, name, interval)
        }
        [alter, knowledge, name, disable, refresh]
            if alter == "ALTER" && knowledge == "KNOWLEDGE" && disable == "DISABLE" && refresh == "REFRESH" =>
        {
            alter_knowledge_schedule_state(context, name, false)
        }
        [alter, knowledge, name, enable, refresh]
            if alter == "ALTER" && knowledge == "KNOWLEDGE" && enable == "ENABLE" && refresh == "REFRESH" =>
        {
            alter_knowledge_schedule_state(context, name, true)
        }
        [register, knowledge, name, model, model_name, source, source_name, chunk_key, chunk_size, overlap_key, overlap]
            if register == "REGISTER" && knowledge == "KNOWLEDGE" && model == "MODEL"
                && source == "SOURCE" && chunk_key == "CHUNK_SIZE" && overlap_key == "OVERLAP" =>
        {
            create_knowledge(context, name, model_name, &[source_name.to_owned()], chunk_size, overlap)
        }
        [register, knowledge, name, model, model_name, sources, source_list, chunk_key, chunk_size, overlap_key, overlap]
            if register == "REGISTER" && knowledge == "KNOWLEDGE" && model == "MODEL"
                && sources == "SOURCES" && chunk_key == "CHUNK_SIZE" && overlap_key == "OVERLAP" =>
        {
            let source_names = source_list.split(',').map(str::to_owned).collect::<Vec<_>>();
            create_knowledge(context, name, model_name, &source_names, chunk_size, overlap)
        }
        [refresh, knowledge, name] if refresh == "REFRESH" && knowledge == "KNOWLEDGE" => {
            refresh_knowledge(context, name)
        }
        _ => Err(error("42601", "expected RUNTIME, MODEL, SOURCE or KNOWLEDGE command")),
    }
}

extern "C" fn command(
    context: *const CommandContext,
    payload: Buffer,
    error_buffer: *mut ErrorBuffer,
    _state: *mut std::ffi::c_void,
) -> i32 {
    let result = std::panic::catch_unwind(|| {
        if payload.ptr.is_null() && payload.len != 0 {
            return Err(error("22023", "command payload has a null buffer"));
        }
        let bytes = if payload.len == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(payload.ptr, payload.len) }
        };
        let command = std::str::from_utf8(bytes)
            .map_err(|_| error("22021", "command payload is not UTF-8"))?;
        run(context, command)
    })
    .unwrap_or_else(|_| Err(error("XX000", "panic in SLM native command")));
    match result {
        Ok(()) => 0,
        Err(value) => {
            write_error(error_buffer, &value);
            -1
        }
    }
}

amphi_command!(slm_command, "slm", false, command);

#[unsafe(no_mangle)]
pub extern "C" fn amphi_abi_version() -> u32 {
    ABI_V1
}

#[unsafe(no_mangle)]
pub extern "C" fn amphi_extension_init(host: *const Host, loader: *mut Loader) -> i32 {
    if host.is_null() {
        return -1;
    }
    let host = unsafe { &*host };
    let Some(get_service) = host.get_service else {
        return -1;
    };
    let service = get_service(b"amphi.command.host\0".as_ptr().cast(), 1);
    if service.is_null() {
        return -1;
    }
    HOST_SERVICE.store(service as usize, Ordering::Release);
    let function_service = get_service(b"amphi.function.host\0".as_ptr().cast(), 1);
    if function_service.is_null() {
        return -1;
    }
    FUNCTION_HOST_SERVICE.store(function_service as usize, Ordering::Release);
    if register_functions(host, loader, &[ask_abi::DEFINITION]) != 0 {
        return -1;
    }
    register_commands(host, loader, &[&slm_command::DEFINITION])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_and_runtime_names_have_a_bounded_identifier_contract() {
        assert!(valid_name("support_bot"));
        assert!(valid_name("runtime-1"));
        assert!(!valid_name(""));
        assert!(!valid_name("1runtime"));
        assert!(!valid_name(&"a".repeat(64)));
    }

    #[test]
    fn runtime_socket_must_be_absolute_and_nul_free() {
        assert!(valid_socket("/run/amphi/slm.sock"));
        assert!(!valid_socket("relative.sock"));
        assert!(!valid_socket("/run/amphi/\0slm.sock"));
    }

    #[test]
    fn artifact_paths_cannot_escape_or_use_absolute_components() {
        assert!(resolve_artifact("/tmp/model.gguf").is_err());
        assert!(resolve_artifact("../model.gguf").is_err());
        assert!(resolve_artifact("./model.gguf").is_err());
    }
}
