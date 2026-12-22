use amphi_sdk::prelude::*;
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;

struct CsvScan {
    rows: Vec<Vec<ProviderValue>>,
    next: usize,
    batch: Vec<u8>,
}

fn options(ptr: *const ProviderOption, count: usize) -> Vec<(String, String)> {
    provider_options(ptr, count)
}

fn option(values: &[(String, String)], name: &str) -> Option<String> {
    values.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
}

extern "C" fn validate_connection(
    ptr: *const ProviderOption,
    count: usize,
    error: *mut ErrorBuffer,
) -> i32 {
    let values = options(ptr, count);
    if values.iter().any(|(name, _)| name != "root") || option(&values, "root").is_none() {
        provider_set_error(error, "22023", "CSV connection requires the root option");
        return -1;
    }
    0
}

extern "C" fn validate_server(
    ptr: *const ProviderOption,
    count: usize,
    error: *mut ErrorBuffer,
) -> i32 {
    let values = options(ptr, count);
    if values.iter().any(|(name, _)| name != "root") || values.iter().filter(|(name, _)| name == "root").count() > 1 {
        provider_set_error(error, "22023", "CSV SERVER does not accept options");
        return -1;
    }
    0
}

extern "C" fn validate_table(
    ptr: *const ProviderOption,
    count: usize,
    error: *mut ErrorBuffer,
) -> i32 {
    let allowed = ["delimiter", "file", "header", "quote"];
    let values = options(ptr, count);
    if values.iter().any(|(name, _)| !allowed.contains(&name.as_str())) {
        provider_set_error(error, "42601", "invalid CSV FOREIGN TABLE option");
        return -1;
    }
    if option(&values, "file").is_none() {
        provider_set_error(error, "22023", "CSV FOREIGN TABLE requires the file option");
        return -1;
    }
    0
}

extern "C" fn open(
    relation: *const ProviderRelation,
    handle: *mut *mut c_void,
    error: *mut ErrorBuffer,
) -> i32 {
    let Some(relation) = provider_relation(relation) else {
        provider_set_error(error, "XX000", "CSV provider received an invalid relation");
        return -1;
    };
    let server_options = options(relation.server_options, relation.server_option_count);
    let table_options = options(relation.table_options, relation.table_option_count);
    let root = option(&server_options, "root").unwrap_or_default();
    let file = match option(&table_options, "file") {
        Some(file) => file,
        None => {
            provider_set_error(error, "22023", "CSV FOREIGN TABLE requires the file option");
            return -1;
        }
    };
    let path = PathBuf::from(&file);
    let path = if path.is_absolute() { path } else { PathBuf::from(root).join(path) };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => {
            provider_set_error(error, "58P01", "CSV source file could not be opened");
            return -1;
        }
    };
    let delimiter = option(&table_options, "delimiter").and_then(|value| value.chars().next()).unwrap_or(',');
    let quote = option(&table_options, "quote").and_then(|value| value.chars().next()).unwrap_or('"');
    let header = option(&table_options, "header").is_some_and(|value| value == "true");
    let columns = provider_relation_columns(relation);
    let mut rows = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        if header && line_number == 0 { continue; }
        if line.is_empty() { continue; }
        let fields = split_csv(line, delimiter, quote);
        if fields.len() != columns.len() {
            provider_set_error(error, "22P04", "CSV row has the wrong number of columns");
            return -1;
        }
        rows.push(fields.into_iter().zip(columns.iter()).map(|(value, (_, oid))| parse_value(value, *oid)).collect());
    }
    let state = provider_state_new(CsvScan { rows, next: 0, batch: Vec::new() });
    if !provider_set_handle(handle, state) {
        provider_state_drop::<CsvScan>(state);
        provider_set_error(error, "XX000", "CSV provider received an invalid handle output");
        return -1;
    }
    0
}

extern "C" fn next_batch(
    handle: *mut c_void,
    max_rows: usize,
    batch: *mut ProviderBatch,
    error: *mut ErrorBuffer,
) -> i32 {
    let Some(state) = provider_state_mut::<CsvScan>(handle) else {
        provider_set_error(error, "XX000", "CSV scan handle is invalid");
        return -1;
    };
    if batch.is_null() {
        provider_set_error(error, "XX000", "CSV batch output is invalid");
        return -1;
    }
    if state.next >= state.rows.len() {
        return 0;
    }
    let end = state.next.saturating_add(max_rows.max(1)).min(state.rows.len());
    state.batch = encode_provider_batch(&state.rows[state.next..end]);
    state.next = end;
    if !provider_write_batch(batch, &state.batch) {
        provider_set_error(error, "XX000", "CSV batch output is invalid");
        return -1;
    }
    1
}

extern "C" fn close(handle: *mut c_void) {
    provider_state_drop::<CsvScan>(handle);
}

fn split_csv(line: &str, delimiter: char, quote: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for character in line.chars() {
        if character == quote { quoted = !quoted; continue; }
        if character == delimiter && !quoted {
            fields.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(character);
        }
    }
    fields.push(current.trim().to_owned());
    fields
}

fn parse_value(value: String, oid: u32) -> ProviderValue {
    if value.eq_ignore_ascii_case("null") { return ProviderValue::Null; }
    match oid {
        16 => ProviderValue::Bool(value.eq_ignore_ascii_case("true")),
        20 => value.parse().map(ProviderValue::Int8).unwrap_or(ProviderValue::Null),
        21 => value.parse().map(ProviderValue::Int2).unwrap_or(ProviderValue::Null),
        23 => value.parse().map(ProviderValue::Int4).unwrap_or(ProviderValue::Null),
        700 | 701 => value.parse().map(ProviderValue::Float8).unwrap_or(ProviderValue::Null),
        17 => ProviderValue::Bytes(value.into_bytes()),
        _ => ProviderValue::Text(value),
    }
}

amphi_provider!(
    csv_provider,
    "csv",
    validate_connection,
    validate_server,
    validate_table,
    open,
    next_batch,
    close,
);

amphi_extension!(functions = [], providers = [csv_provider]);
