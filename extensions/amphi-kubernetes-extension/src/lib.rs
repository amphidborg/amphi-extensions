#![allow(unsafe_code)]

use amphi_sdk::prelude::*;
use kube::{Api, Client, Config, api::{ApiResource, DynamicObject, ListParams}, config::{KubeConfigOptions, Kubeconfig}};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

const PUBLIC_SCHEMA: u32 = 2200;
const RELATIONS: &[(&str, &str, &[(&str, &str)])] = &[
    ("pods", "kube_pods", &[("namespace", "text"), ("name", "text"), ("phase", "text"), ("node_name", "text"), ("labels", "text")]),
    ("nodes", "kube_nodes", &[("name", "text"), ("ready", "boolean"), ("labels", "text")]),
    ("namespaces", "kube_namespaces", &[("name", "text"), ("status", "text"), ("labels", "text")]),
];

static HOST_SERVICE: AtomicUsize = AtomicUsize::new(0);

fn error(state: &str, message: impl Into<String>) -> amphi_sdk::Error {
    amphi_sdk::Error::new(state, message)
}

fn oid(value: &Value) -> amphi_sdk::Result<u32> {
    value
        .get("oid")
        .and_then(Value::as_u64)
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| error("XX000", "extension object has no valid OID"))
}

fn host(context: *const CommandContext, operation: &str, request: Value) -> amphi_sdk::Result<Value> {
    let service = HOST_SERVICE.load(Ordering::Acquire) as *const CommandHostService;
    if service.is_null() {
        return Err(error("XX000", "Amphi command host service is unavailable"));
    }
    amphi_sdk::command_host_json(service, context, operation, &request)
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn validate_kubeconfig(config: &str, requested_context: Option<&str>) -> amphi_sdk::Result<(String, String, String)> {
    if config.len() > 1024 * 1024 {
        return Err(error("22023", "kubeconfig exceeds the 1 MiB limit"));
    }
    let parsed = Kubeconfig::from_yaml(config)
        .map_err(|_| error("22023", "unsupported kubeconfig: invalid YAML or Config"))?;
    if parsed.api_version.as_deref() != Some("v1") || parsed.kind.as_deref() != Some("Config") {
        return Err(error("22023", "unsupported kubeconfig: expected apiVersion v1 Config"));
    }
    let context_name = requested_context
        .map(str::to_owned)
        .or_else(|| parsed.current_context.clone())
        .ok_or_else(|| error("22023", "kubeconfig has no current context"))?;
    let context = parsed.contexts.iter().find(|entry| entry.name == context_name)
        .and_then(|entry| entry.context.as_ref())
        .ok_or_else(|| error("42704", "kubernetes context is not present in kubeconfig"))?;
    let cluster = parsed.clusters.iter().find(|entry| entry.name == context.cluster)
        .and_then(|entry| entry.cluster.as_ref())
        .ok_or_else(|| error("22023", "kubeconfig context has no cluster"))?;
    let server = cluster.server.as_deref()
        .ok_or_else(|| error("22023", "unsupported kubeconfig: cluster server is missing"))?;
    if !server.starts_with("https://") || server.len() > 2048 || server.chars().any(char::is_whitespace)
        || server.contains(['?', '#', '@'])
    {
        return Err(error("0A000", "Kubernetes endpoint must be a valid HTTPS URL"));
    }
    let auth = parsed.auth_infos.iter().find(|entry| Some(entry.name.as_str()) == context.user.as_deref())
        .and_then(|entry| entry.auth_info.as_ref())
        .ok_or_else(|| error("22023", "kubeconfig context has no user"))?;
    if auth.exec.is_some() {
        return Err(error("0A000", "kubernetes exec-auth is not supported by this pilot"));
    }
    let credential = if auth.token.is_some() { "token" }
        else if auth.client_certificate_data.is_some() && auth.client_key_data.is_some() { "client_certificate" }
        else { return Err(error("0A000", "kubeconfig must provide token or client certificate credentials")); };
    Ok((context_name, server.to_owned(), credential.to_owned()))
}

fn normalize(command: &str) -> String {
    command.split_whitespace().map(|word| match word.to_ascii_uppercase().as_str() {
        "PING" | "CHECK" | "CONNECTION" | "CREATE" | "ALTER" | "DROP" | "USE" |
        "SECRET" | "CONTEXT" | "SCHEMA" | "PREFIX" => word.to_ascii_uppercase(),
        _ => word.to_owned(),
    }).collect::<Vec<_>>().join(" ")
}

fn options(secret: &str, context: Option<&str>) -> Vec<Value> {
    let mut result = vec![json!({"name": "kubeconfig", "value": format!("SECRET {secret}")})];
    if let Some(context) = context { result.push(json!({"name": "context", "value": context})); }
    result
}

fn field(object: &Value, name: &str) -> Option<String> {
    object.get("fields")?.as_array()?.iter().find(|field| field.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|field| field.get("value")).and_then(Value::as_str).map(str::to_owned)
}

fn create(context: *const CommandContext, name: &str, secret: &str, selected_context: Option<&str>, schema: &str, prefix: &str) -> amphi_sdk::Result<()> {
    if !identifier(name) || !identifier(schema) || (!prefix.is_empty() && !identifier(prefix.trim_end_matches('_'))) {
        return Err(error("42602", "invalid Kubernetes connection identifier"));
    }
    let object = host(context, "create_object", json!({
        "kind": "connection", "schema": PUBLIC_SCHEMA, "name": name, "format_version": 1,
        "restore_sql": format!("EXTENSION kubernetes CREATE CONNECTION {name} SECRET {secret}"),
        "fields": [
            {"name": "secret_name", "value": secret},
            {"name": "schema_name", "value": schema},
            {"name": "prefix", "value": prefix}
        ], "dependencies": []
    }))?;
    let object = host(context, "register_secret_dependency", json!({"oid": oid(&object)?, "name": secret}))?;
    let secret_value = host(context, "resolve_secret", json!({"oid": oid(&object)?, "name": secret}))?;
    let kubeconfig = secret_value.as_str().ok_or_else(|| error("XX000", "resolved kubeconfig is not text"))?;
    let (resolved_context, server, credential) = validate_kubeconfig(kubeconfig, selected_context)?;
    let fields = json!([
        {"name": "secret_name", "value": secret}, {"name": "credential_kind", "value": credential},
        {"name": "context", "value": resolved_context}, {"name": "server", "value": server},
        {"name": "schema_name", "value": schema}, {"name": "prefix", "value": prefix}
    ]);
    let object = host(context, "alter_object", json!({"oid": oid(&object)?, "format_version": 1, "fields": fields, "dependencies": []}))?;
    let object_oid = oid(&object)?;
    host(context, "create_external_connection", json!({"source_object": object_oid, "name": name, "provider": "kubernetes", "options": options(secret, selected_context)}))?;
    for (resource, relation, columns) in RELATIONS {
        host(context, "create_managed_relation", json!({
            "source_object": object_oid, "connection": name, "schema": schema,
            "name": format!("{prefix}{relation}"), "provider": "kubernetes",
            "columns": columns.iter().map(|(name, ty)| json!({"name": name, "type": ty})).collect::<Vec<_>>(),
            "options": [{"name": "resource", "value": resource}], "dependencies": [object_oid],
            "comment": "Read-only Kubernetes resource relation managed by amphi_kubernetes"
        }))?;
    }
    host(context, "set_object_comment", json!({"oid": object_oid, "comment": "Kubernetes connection"}))?;
    host(context, "set_object_tag", json!({"oid": object_oid, "key": "provider", "value": "kubernetes"}))?;
    Ok(())
}

fn drop_connection(context: *const CommandContext, object: &Value) -> amphi_sdk::Result<()> {
    let object_oid = oid(object)?;
    let schema = field(object, "schema_name").unwrap_or_else(|| "public".to_owned());
    let prefix = field(object, "prefix").unwrap_or_default();
    for (_, relation, _) in RELATIONS {
        host(context, "drop_managed_relation", json!({"schema": schema, "name": format!("{prefix}{relation}")}))?;
    }
    host(context, "drop_managed_server", json!({"name": format!("__amphi_ext_{object_oid}")}))?;
    host(context, "drop_external_connection", json!({"source_object": object_oid, "name": object.get("name").and_then(Value::as_str).unwrap_or_default()}))?;
    host(context, "drop_object", json!({"oid": object_oid}))?;
    Ok(())
}

fn run(context: *const CommandContext, command: &str) -> amphi_sdk::Result<()> {
    let normalized = normalize(command);
    let words: Vec<&str> = normalized.split_whitespace().collect();
    if words.as_slice() == ["PING"] { return Ok(()); }
    if words.len() >= 5 && words[0] == "CREATE" && words[1] == "CONNECTION" && words[3] == "SECRET" {
        let mut selected_context = None; let mut schema = "public"; let mut prefix = ""; let mut index = 5;
        while index < words.len() {
            match words[index] {
                "CONTEXT" if index + 1 < words.len() => { selected_context = Some(words[index + 1]); index += 2; }
                "SCHEMA" if index + 1 < words.len() => { schema = words[index + 1]; index += 2; }
                "PREFIX" if index + 1 < words.len() => { prefix = words[index + 1]; index += 2; }
                _ => return Err(error("42601", "invalid Kubernetes CREATE CONNECTION command")),
            }
        }
        return create(context, words[2], words[4], selected_context, schema, prefix);
    }
    match words.as_slice() {
        ["CHECK", "CONNECTION", name] => {
            let object = host(context, "find_object", json!({"extension": "amphi_kubernetes", "kind": "connection", "schema": PUBLIC_SCHEMA, "name": name}))?;
            if object.is_null() { return Err(error("42704", format!("kubernetes connection \"{name}\" is absent"))); }
            let secret = field(&object, "secret_name").ok_or_else(|| error("XX000", "kubernetes connection secret reference is unavailable"))?;
            let value = host(context, "resolve_secret", json!({"oid": oid(&object)?, "name": secret}))?;
            validate_kubeconfig(value.as_str().ok_or_else(|| error("XX000", "resolved kubeconfig is not text"))?, None).map(|_| ())
        }
        ["DROP", "CONNECTION", name] => {
            let object = host(context, "find_object", json!({"extension": "amphi_kubernetes", "kind": "connection", "schema": PUBLIC_SCHEMA, "name": name}))?;
            if object.is_null() { return Err(error("42704", format!("kubernetes connection \"{name}\" is absent"))); }
            host(context, "check_object_privilege", json!({"oid": oid(&object)?, "privilege": "usage"}))?;
            drop_connection(context, &object)
        }
        _ => Err(error("42601", "expected PING, CREATE/CHECK/DROP CONNECTION")),
    }
}

struct ProviderState {
    runtime: tokio::runtime::Runtime,
    kubeconfig: String,
    context: Option<String>,
    resource: String,
    namespace: Option<String>,
    name: Option<String>,
    labels: Option<String>,
    limit: Option<u32>,
    columns: Vec<String>,
    rows: Vec<Vec<ProviderValue>>,
    offset: usize,
    encoded: Vec<u8>,
}

fn provider_option(options: &[(String, String)], name: &str) -> Option<String> {
    options.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
}

extern "C" fn provider_validate(options: *const ProviderOption, count: usize, error_buffer: *mut ErrorBuffer) -> i32 {
    let options = provider_options(options, count);
    if provider_option(&options, "kubeconfig").is_none() {
        provider_set_error(error_buffer, "22023", "Kubernetes connection requires kubeconfig");
        return -1;
    }
    match validate_kubeconfig(&provider_option(&options, "kubeconfig").unwrap_or_default(), provider_option(&options, "context").as_deref()) {
        Ok(_) => 0,
        Err(value) => { provider_set_error(error_buffer, &value.sqlstate, &value.message); -1 }
    }
}

extern "C" fn provider_validate_server(_options: *const ProviderOption, _count: usize, _error_buffer: *mut ErrorBuffer) -> i32 { 0 }

extern "C" fn provider_validate_table(options: *const ProviderOption, count: usize, error_buffer: *mut ErrorBuffer) -> i32 {
    let options = provider_options(options, count);
    if provider_option(&options, "resource").is_none() {
        provider_set_error(error_buffer, "22023", "Kubernetes foreign table requires resource");
        return -1;
    }
    if relation_resource(&provider_option(&options, "resource").unwrap_or_default()).is_none() {
        provider_set_error(error_buffer, "0A000", "unsupported Kubernetes resource");
        return -1;
    }
    0
}

fn relation_resource(resource: &str) -> Option<(ApiResource, bool)> {
    match resource {
        "pods" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "Pod".into(), plural: "pods".into() }, true)),
        "nodes" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "Node".into(), plural: "nodes".into() }, false)),
        "namespaces" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "Namespace".into(), plural: "namespaces".into() }, false)),
        "services" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "Service".into(), plural: "services".into() }, true)),
        "deployments" => Some((ApiResource { group: "apps".into(), version: "v1".into(), api_version: "apps/v1".into(), kind: "Deployment".into(), plural: "deployments".into() }, true)),
        "statefulsets" => Some((ApiResource { group: "apps".into(), version: "v1".into(), api_version: "apps/v1".into(), kind: "StatefulSet".into(), plural: "statefulsets".into() }, true)),
        "daemonsets" => Some((ApiResource { group: "apps".into(), version: "v1".into(), api_version: "apps/v1".into(), kind: "DaemonSet".into(), plural: "daemonsets".into() }, true)),
        "jobs" => Some((ApiResource { group: "batch".into(), version: "v1".into(), api_version: "batch/v1".into(), kind: "Job".into(), plural: "jobs".into() }, true)),
        "cronjobs" => Some((ApiResource { group: "batch".into(), version: "v1".into(), api_version: "batch/v1".into(), kind: "CronJob".into(), plural: "cronjobs".into() }, true)),
        "events" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "Event".into(), plural: "events".into() }, true)),
        "persistentvolumeclaims" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "PersistentVolumeClaim".into(), plural: "persistentvolumeclaims".into() }, true)),
        "persistentvolumes" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "PersistentVolume".into(), plural: "persistentvolumes".into() }, false)),
        "resourcequotas" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "ResourceQuota".into(), plural: "resourcequotas".into() }, true)),
        "limitranges" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "LimitRange".into(), plural: "limitranges".into() }, true)),
        "ingresses" => Some((ApiResource { group: "networking.k8s.io".into(), version: "v1".into(), api_version: "networking.k8s.io/v1".into(), kind: "Ingress".into(), plural: "ingresses".into() }, true)),
        "networkpolicies" => Some((ApiResource { group: "networking.k8s.io".into(), version: "v1".into(), api_version: "networking.k8s.io/v1".into(), kind: "NetworkPolicy".into(), plural: "networkpolicies".into() }, true)),
        "serviceaccounts" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "ServiceAccount".into(), plural: "serviceaccounts".into() }, true)),
        "roles" => Some((ApiResource { group: "rbac.authorization.k8s.io".into(), version: "v1".into(), api_version: "rbac.authorization.k8s.io/v1".into(), kind: "Role".into(), plural: "roles".into() }, true)),
        "rolebindings" => Some((ApiResource { group: "rbac.authorization.k8s.io".into(), version: "v1".into(), api_version: "rbac.authorization.k8s.io/v1".into(), kind: "RoleBinding".into(), plural: "rolebindings".into() }, true)),
        "clusterroles" => Some((ApiResource { group: "rbac.authorization.k8s.io".into(), version: "v1".into(), api_version: "rbac.authorization.k8s.io/v1".into(), kind: "ClusterRole".into(), plural: "clusterroles".into() }, false)),
        "clusterrolebindings" => Some((ApiResource { group: "rbac.authorization.k8s.io".into(), version: "v1".into(), api_version: "rbac.authorization.k8s.io/v1".into(), kind: "ClusterRoleBinding".into(), plural: "clusterrolebindings".into() }, false)),
        "configmaps" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "ConfigMap".into(), plural: "configmaps".into() }, true)),
        "secrets" => Some((ApiResource { group: "".into(), version: "v1".into(), api_version: "v1".into(), kind: "Secret".into(), plural: "secrets".into() }, true)),
        "replicasets" => Some((ApiResource { group: "apps".into(), version: "v1".into(), api_version: "apps/v1".into(), kind: "ReplicaSet".into(), plural: "replicasets".into() }, true)),
        "poddisruptionbudgets" => Some((ApiResource { group: "policy".into(), version: "v1".into(), api_version: "policy/v1".into(), kind: "PodDisruptionBudget".into(), plural: "poddisruptionbudgets".into() }, true)),
        "horizontalpodautoscalers" => Some((ApiResource { group: "autoscaling".into(), version: "v2".into(), api_version: "autoscaling/v2".into(), kind: "HorizontalPodAutoscaler".into(), plural: "horizontalpodautoscalers".into() }, true)),
        "priorityclasses" => Some((ApiResource { group: "scheduling.k8s.io".into(), version: "v1".into(), api_version: "scheduling.k8s.io/v1".into(), kind: "PriorityClass".into(), plural: "priorityclasses".into() }, false)),
        "endpointslices" => Some((ApiResource { group: "discovery.k8s.io".into(), version: "v1".into(), api_version: "discovery.k8s.io/v1".into(), kind: "EndpointSlice".into(), plural: "endpointslices".into() }, true)),
        "storageclasses" => Some((ApiResource { group: "storage.k8s.io".into(), version: "v1".into(), api_version: "storage.k8s.io/v1".into(), kind: "StorageClass".into(), plural: "storageclasses".into() }, false)),
        "volumeattachments" => Some((ApiResource { group: "storage.k8s.io".into(), version: "v1".into(), api_version: "storage.k8s.io/v1".into(), kind: "VolumeAttachment".into(), plural: "volumeattachments".into() }, false)),
        _ => None,
    }
}

extern "C" fn provider_open(relation: *const ProviderRelation, output: *mut *mut std::ffi::c_void, error_buffer: *mut ErrorBuffer) -> i32 {
    let Some(relation) = provider_relation(relation) else { provider_set_error(error_buffer, "22023", "Kubernetes relation is null"); return -1; };
    let server_options = provider_options(relation.server_options, relation.server_option_count);
    let table_options = provider_options(relation.table_options, relation.table_option_count);
    let Some(resource) = provider_option(&table_options, "resource") else { provider_set_error(error_buffer, "22023", "Kubernetes table requires resource"); return -1; };
    if relation_resource(&resource).is_none() { provider_set_error(error_buffer, "0A000", "this native Kubernetes slice supports pods, nodes and namespaces"); return -1; }
    let Some(kubeconfig) = provider_option(&server_options, "kubeconfig") else { provider_set_error(error_buffer, "22023", "Kubernetes connection requires kubeconfig"); return -1; };
    let columns = provider_relation_columns(relation).into_iter().map(|(name, _)| name).collect();
    let state = ProviderState {
        runtime: match tokio::runtime::Runtime::new() { Ok(value) => value, Err(_) => { provider_set_error(error_buffer, "XX000", "could not create Kubernetes runtime"); return -1; } },
        kubeconfig,
        context: provider_option(&server_options, "context"),
        resource,
        namespace: provider_option(&table_options, "namespace"),
        name: provider_option(&table_options, "name"),
        labels: provider_option(&table_options, "labels"),
        limit: provider_option(&table_options, "limit").and_then(|value| value.parse().ok()),
        columns,
        rows: Vec::new(), offset: 0, encoded: Vec::new(),
    };
    if !provider_set_handle(output, provider_state_new(state)) { provider_set_error(error_buffer, "XX000", "could not allocate Kubernetes relation"); return -1; }
    0
}

fn object_labels(value: &Value) -> String {
    value.get("metadata").and_then(|metadata| metadata.get("labels")).and_then(Value::as_object)
        .map(|labels| labels.iter().map(|(key, value)| format!("{key}={}", value.as_str().unwrap_or_default())).collect::<Vec<_>>().join(","))
        .unwrap_or_default()
}

fn object_rows(resource: &str, columns: &[String], value: &Value) -> Vec<ProviderValue> {
    let at = |path: &[&str]| path.iter().try_fold(value, |current, key| current.get(*key));
    let text = |path: &[&str]| at(path).and_then(Value::as_str).map(|value| ProviderValue::Text(value.to_owned())).unwrap_or(ProviderValue::Null);
    let int = |path: &[&str]| at(path).and_then(Value::as_i64).map(ProviderValue::Int8).unwrap_or(ProviderValue::Null);
    let boolean = |path: &[&str]| at(path).and_then(Value::as_bool).map(ProviderValue::Bool).unwrap_or(ProviderValue::Null);
    let json_text = |path: &[&str]| at(path).map(|value| ProviderValue::Text(value.to_string())).unwrap_or(ProviderValue::Null);
    let keys = |path: &[&str]| at(path).and_then(Value::as_object).map(|object| ProviderValue::Text(object.keys().cloned().collect::<Vec<_>>().join(","))).unwrap_or(ProviderValue::Null);
    let array = |path: &[&str]| at(path).and_then(Value::as_array).map(|values| ProviderValue::Text(values.iter().map(ToString::to_string).collect::<Vec<_>>().join(","))).unwrap_or(ProviderValue::Null);
    let labels = ProviderValue::Text(object_labels(value));
    columns.iter().map(|column| match (resource, column.as_str()) {
        ("pods", "namespace") => text(&["metadata", "namespace"]),
        ("pods", "name") => text(&["metadata", "name"]),
        ("pods", "phase") => text(&["status", "phase"]),
        ("pods", "node_name") => text(&["spec", "nodeName"]),
        ("pods", "labels") | ("nodes", "labels") | ("namespaces", "labels") => labels.clone(),
        ("nodes", "name") | ("namespaces", "name") => text(&["metadata", "name"]),
        ("nodes", "ready") => {
            let ready = value.get("status").and_then(|status| status.get("conditions")).and_then(Value::as_array).and_then(|conditions| conditions.iter().find(|condition| condition.get("type").and_then(Value::as_str) == Some("Ready"))).and_then(|condition| condition.get("status")).and_then(Value::as_str).map(|status| ProviderValue::Bool(status == "True"));
            ready.unwrap_or(ProviderValue::Null)
        }
        ("namespaces", "status") => text(&["status", "phase"]),
        ("services", "type") => text(&["spec", "type"]),
        ("services", "cluster_ip") => text(&["spec", "clusterIP"]),
        ("services", "external_ips") => array(&["spec", "externalIPs"]),
        ("services", "selector") => json_text(&["spec", "selector"]),
        ("services", "ports") => json_text(&["spec", "ports"]),
        ("deployments", "replicas") | ("statefulsets", "replicas") => int(&["spec", "replicas"]),
        ("deployments", "ready_replicas") | ("statefulsets", "ready_replicas") => int(&["status", "readyReplicas"]),
        ("deployments", "available_replicas") => int(&["status", "availableReplicas"]),
        ("deployments", "updated_replicas") => int(&["status", "updatedReplicas"]),
        ("daemonsets", "desired") => int(&["status", "desiredNumberScheduled"]),
        ("daemonsets", "current") => int(&["status", "currentNumberScheduled"]),
        ("daemonsets", "ready") => int(&["status", "numberReady"]),
        ("daemonsets", "updated") => int(&["status", "updatedNumberScheduled"]),
        ("jobs", "completions") => int(&["spec", "completions"]),
        ("jobs", "succeeded") => int(&["status", "succeeded"]),
        ("jobs", "failed") => int(&["status", "failed"]),
        ("jobs", "active") => int(&["status", "active"]),
        ("jobs", "status") => json_text(&["status", "conditions"]),
        ("cronjobs", "schedule") => text(&["spec", "schedule"]),
        ("cronjobs", "suspend") => boolean(&["spec", "suspend"]),
        ("cronjobs", "last_schedule") => text(&["status", "lastScheduleTime"]),
        ("cronjobs", "active") => int(&["status", "active"]),
        ("events", "reason") => text(&["reason"]),
        ("events", "type") => text(&["type"]),
        ("events", "message") => text(&["message"]),
        ("events", "involved_kind") => text(&["involvedObject", "kind"]),
        ("events", "involved_name") => text(&["involvedObject", "name"]),
        ("events", "first_timestamp") => text(&["firstTimestamp"]),
        ("events", "last_timestamp") => text(&["lastTimestamp"]),
        ("persistentvolumeclaims", "status") => text(&["status", "phase"]),
        ("persistentvolumeclaims", "volume") => text(&["spec", "volumeName"]),
        ("persistentvolumeclaims", "capacity") => json_text(&["status", "capacity"]),
        ("persistentvolumeclaims", "access_modes") => array(&["status", "accessModes"]),
        ("persistentvolumeclaims", "storage_class") => text(&["spec", "storageClassName"]),
        ("persistentvolumes", "status") => text(&["status", "phase"]),
        ("persistentvolumes", "capacity") => json_text(&["spec", "capacity"]),
        ("persistentvolumes", "claim_namespace") => text(&["spec", "claimRef", "namespace"]),
        ("persistentvolumes", "claim_name") => text(&["spec", "claimRef", "name"]),
        ("persistentvolumes", "storage_class") => text(&["spec", "storageClassName"]),
        ("persistentvolumes", "access_modes") => array(&["spec", "accessModes"]),
        ("resourcequotas", "hard") => json_text(&["status", "hard"]),
        ("resourcequotas", "used") => json_text(&["status", "used"]),
        ("limitranges", "limits") => json_text(&["spec", "limits"]),
        ("ingresses", "class_name") => text(&["spec", "ingressClassName"]),
        ("ingresses", "hosts") => json_text(&["spec", "rules"]),
        ("ingresses", "addresses") => json_text(&["status", "loadBalancer"]),
        ("networkpolicies", "policy_types") => array(&["spec", "policyTypes"]),
        ("networkpolicies", "pod_selector") => json_text(&["spec", "podSelector", "matchLabels"]),
        ("serviceaccounts", "secrets_count") => at(&["secrets"]).and_then(Value::as_array).map(|values| ProviderValue::Int8(values.len() as i64)).unwrap_or(ProviderValue::Null),
        ("serviceaccounts", "image_pull_secrets") => json_text(&["imagePullSecrets"]),
        ("roles", "rules") | ("clusterroles", "rules") => json_text(&["rules"]),
        ("rolebindings", "role_kind") | ("clusterrolebindings", "role_kind") => text(&["roleRef", "kind"]),
        ("rolebindings", "role_name") | ("clusterrolebindings", "role_name") => text(&["roleRef", "name"]),
        ("rolebindings", "subjects") | ("clusterrolebindings", "subjects") => json_text(&["subjects"]),
        ("configmaps", "data_keys") => keys(&["data"]),
        ("configmaps", "binary_data_keys") => keys(&["binaryData"]),
        ("secrets", "secret_type") => text(&["type"]),
        ("secrets", "data_keys") => keys(&["data"]),
        ("replicasets", "replicas") => int(&["spec", "replicas"]),
        ("replicasets", "ready_replicas") => int(&["status", "readyReplicas"]),
        ("replicasets", "available_replicas") => int(&["status", "availableReplicas"]),
        ("replicasets", "fully_labeled_replicas") => int(&["status", "fullyLabeledReplicas"]),
        ("poddisruptionbudgets", "min_available") => text(&["spec", "minAvailable"]),
        ("poddisruptionbudgets", "max_unavailable") => text(&["spec", "maxUnavailable"]),
        ("poddisruptionbudgets", "healthy") => int(&["status", "currentHealthy"]),
        ("poddisruptionbudgets", "desired_healthy") => int(&["status", "desiredHealthy"]),
        ("poddisruptionbudgets", "disruptions_allowed") => int(&["status", "disruptionsAllowed"]),
        ("poddisruptionbudgets", "selector") => json_text(&["spec", "selector", "matchLabels"]),
        ("horizontalpodautoscalers", "target_kind") => text(&["spec", "scaleTargetRef", "kind"]),
        ("horizontalpodautoscalers", "target_name") => text(&["spec", "scaleTargetRef", "name"]),
        ("horizontalpodautoscalers", "min_replicas") => int(&["spec", "minReplicas"]),
        ("horizontalpodautoscalers", "max_replicas") => int(&["spec", "maxReplicas"]),
        ("horizontalpodautoscalers", "current_replicas") => int(&["status", "currentReplicas"]),
        ("horizontalpodautoscalers", "desired_replicas") => int(&["status", "desiredReplicas"]),
        ("horizontalpodautoscalers", "current_cpu_utilization") => int(&["status", "currentCPUUtilizationPercentage"]),
        ("horizontalpodautoscalers", "target_cpu_utilization") => int(&["spec", "targetCPUUtilizationPercentage"]),
        ("priorityclasses", "value") => int(&["value"]),
        ("priorityclasses", "global_default") => boolean(&["globalDefault"]),
        ("priorityclasses", "description") => text(&["description"]),
        ("priorityclasses", "preemption_policy") => text(&["preemptionPolicy"]),
        ("endpointslices", "address_type") => text(&["addressType"]),
        ("endpointslices", "ports") => json_text(&["ports"]),
        ("endpointslices", "endpoints") => json_text(&["endpoints"]),
        ("storageclasses", "provisioner") => text(&["provisioner"]),
        ("storageclasses", "reclaim_policy") => text(&["reclaimPolicy"]),
        ("storageclasses", "volume_binding_mode") => text(&["volumeBindingMode"]),
        ("storageclasses", "allow_volume_expansion") => boolean(&["allowVolumeExpansion"]),
        ("storageclasses", "mount_options") => array(&["mountOptions"]),
        ("volumeattachments", "attacher") => text(&["spec", "attacher"]),
        ("volumeattachments", "node_name") => text(&["spec", "nodeName"]),
        ("volumeattachments", "source_kind") => text(&["spec", "source", "inlineVolumeSpec", "kind"]),
        ("volumeattachments", "source_name") => text(&["spec", "source", "persistentVolumeName"]),
        ("volumeattachments", "attached") => boolean(&["status", "attached"]),
        ("volumeattachments", "attach_error") => text(&["status", "attachError", "message"]),
        ("volumeattachments", "detach_error") => text(&["status", "detachError", "message"]),
        (_, "namespace") => text(&["metadata", "namespace"]),
        (_, "name") => text(&["metadata", "name"]),
        (_, "labels") => labels.clone(),
        (_, "status") => text(&["status", "phase"]),
        _ => ProviderValue::Null,
    }).collect()
}

extern "C" fn provider_next(state: *mut std::ffi::c_void, max_rows: usize, output: *mut ProviderBatch, error_buffer: *mut ErrorBuffer) -> i32 {
    let Some(state) = provider_state_mut::<ProviderState>(state) else { provider_set_error(error_buffer, "XX000", "Kubernetes provider handle is null"); return -1; };
    if state.offset >= state.rows.len() {
        let Some((resource, namespaced)) = relation_resource(&state.resource) else { provider_set_error(error_buffer, "0A000", "unsupported Kubernetes resource"); return -1; };
        let result: std::result::Result<Value, String> = state.runtime.block_on(async {
            let kubeconfig = Kubeconfig::from_yaml(&state.kubeconfig).map_err(|error| error.to_string())?;
            let options = KubeConfigOptions { context: state.context.clone(), ..KubeConfigOptions::default() };
            let config = Config::from_custom_kubeconfig(kubeconfig, &options).await.map_err(|error| error.to_string())?;
            let client = Client::try_from(config).map_err(|error| error.to_string())?;
            let api: Api<DynamicObject> = if namespaced {
                if let Some(namespace) = state.namespace.as_deref() { Api::namespaced_with(client, namespace, &resource) } else { Api::all_with(client, &resource) }
            } else { Api::all_with(client, &resource) };
            let params = ListParams { label_selector: state.labels.clone(), field_selector: state.name.as_ref().map(|name| format!("metadata.name={name}")), limit: state.limit, ..ListParams::default() };
            let list = api.list(&params).await.map_err(|error| error.to_string())?;
            serde_json::to_value(list).map_err(|error| error.to_string())
        });
        let list = match result { Ok(value) => value, Err(message) => { provider_set_error(error_buffer, "XX000", &message); return -1; } };
        state.rows = list.get("items").and_then(Value::as_array).map(|items| items.iter().map(|item| object_rows(&state.resource, &state.columns, item)).collect()).unwrap_or_default();
        state.offset = 0;
    }
    if state.offset >= state.rows.len() { provider_write_batch(output, &[]); return 0; }
    let end = state.offset.saturating_add(max_rows.max(1)).min(state.rows.len());
    state.encoded = encode_provider_batch(&state.rows[state.offset..end]);
    state.offset = end;
    if !provider_write_batch(output, &state.encoded) { provider_set_error(error_buffer, "XX000", "could not return Kubernetes batch"); return -1; }
    0
}

extern "C" fn provider_close(state: *mut std::ffi::c_void) { provider_state_drop::<ProviderState>(state); }

amphi_provider!(kubernetes_provider, "kubernetes", provider_validate, provider_validate_server, provider_validate_table, provider_open, provider_next, provider_close);

extern "C" fn command(context: *const CommandContext, payload: Buffer, error_buffer: *mut ErrorBuffer, _state: *mut std::ffi::c_void) -> i32 {
    let result = std::panic::catch_unwind(|| {
        if payload.ptr.is_null() && payload.len != 0 { return Err(error("22023", "command payload has a null buffer")); }
        let bytes = if payload.len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(payload.ptr, payload.len) } };
        let command = std::str::from_utf8(bytes).map_err(|_| error("22021", "command payload is not UTF-8"))?;
        run(context, command)
    }).unwrap_or_else(|_| Err(error("XX000", "panic in Kubernetes native command")));
    match result { Ok(()) => 0, Err(value) => { amphi_sdk::write_error(error_buffer, &value); -1 } }
}

amphi_command!(kubernetes_command, "kubernetes", false, command);

#[unsafe(no_mangle)]
pub extern "C" fn amphi_abi_version() -> u32 { ABI_V1 }

#[unsafe(no_mangle)]
pub extern "C" fn amphi_extension_init(host: *const Host, loader: *mut Loader) -> i32 {
    if host.is_null() { return -1; }
    let host = unsafe { &*host };
    let Some(get_service) = host.get_service else { return -1 };
    let service = get_service(b"amphi.command.host\0".as_ptr().cast(), 1);
    if service.is_null() { return -1; }
    HOST_SERVICE.store(service as usize, Ordering::Release);
    if register_commands(host, loader, &[&kubernetes_command::DEFINITION]) != 0 { return -1; }
    register_providers(host, loader, &[&kubernetes_provider::DEFINITION])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_provider_accepts_every_supported_top_level_resource() {
        for resource in [
            "pods", "nodes", "namespaces", "services", "deployments", "statefulsets",
            "daemonsets", "jobs", "cronjobs", "events", "persistentvolumeclaims",
            "persistentvolumes", "resourcequotas", "limitranges", "ingresses",
            "networkpolicies", "serviceaccounts", "roles", "rolebindings", "clusterroles",
            "clusterrolebindings", "configmaps", "secrets", "replicasets",
            "poddisruptionbudgets", "horizontalpodautoscalers", "priorityclasses",
            "endpointslices", "storageclasses", "volumeattachments",
        ] {
            assert!(relation_resource(resource).is_some(), "resource {resource} must be registered");
        }
    }

    #[test]
    fn native_provider_maps_standard_resource_columns() {
        let value = json!({
            "metadata": {"namespace": "prod", "name": "api", "labels": {"app": "api"}},
            "spec": {"replicas": 3, "type": "ClusterIP", "clusterIP": "10.0.0.1"},
            "status": {"readyReplicas": 2, "phase": "Running"}
        });
        let rows = object_rows("deployments", &["namespace".into(), "name".into(), "replicas".into(), "ready_replicas".into(), "labels".into()], &value);
        assert_eq!(rows[0], ProviderValue::Text("prod".into()));
        assert_eq!(rows[1], ProviderValue::Text("api".into()));
        assert_eq!(rows[2], ProviderValue::Int8(3));
        assert_eq!(rows[3], ProviderValue::Int8(2));
        assert_eq!(rows[4], ProviderValue::Text("app=api".into()));
    }

    #[test]
    fn native_provider_maps_json_and_boolean_columns() {
        let value = json!({
            "metadata": {"name": "svc"},
            "spec": {"selector": {"app": "api"}, "ports": [{"port": 80}], "suspend": true},
            "status": {"attached": true}
        });
        let service = object_rows("services", &["selector".into(), "ports".into()], &value);
        assert_eq!(service[0], ProviderValue::Text("{\"app\":\"api\"}".into()));
        assert_eq!(service[1], ProviderValue::Text("[{\"port\":80}]".into()));
        let cron = object_rows("cronjobs", &["suspend".into()], &value);
        assert_eq!(cron[0], ProviderValue::Bool(true));
    }
}
