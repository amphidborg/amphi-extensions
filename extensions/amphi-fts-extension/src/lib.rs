//! Native FTS extension. The engine assigns the OID of vector; this package only names it.

#![allow(unsafe_code)]

use amphi_sdk::prelude::*;
use std::cell::RefCell;
use std::ffi::{c_char, c_void};

const VECTOR_NAME: &[u8] = b"vector\0";
const TEXT_NAME: &[u8] = b"text\0";
const TYPE_TAG: u32 = EXT;

thread_local! {
    static RETURN_BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn normalize(text: &str) -> Vec<u8> {
    let mut terms = text
        .chars()
        .map(|character| if character.is_alphanumeric() { character.to_ascii_lowercase() } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    terms.sort();
    terms.dedup();
    terms.join("\0").into_bytes()
}

fn terms(bytes: &[u8]) -> Vec<&str> {
    std::str::from_utf8(bytes).unwrap_or_default().split('\0').filter(|term| !term.is_empty()).collect()
}

fn set_buffer(output: *mut Value, tag: u32, type_oid: u32, bytes: &[u8]) -> Result<()> {
    if output.is_null() {
        return Err(Error::new("XX000", "native FTS callback has no output"));
    }
    RETURN_BUFFER.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.clear();
        slot.extend_from_slice(bytes);
        let value = Value {
            tag,
            type_oid,
            value: ValueUnion { buffer: Buffer { ptr: slot.as_ptr(), len: slot.len() } },
        };
        unsafe { *output = value; }
    });
    Ok(())
}

fn set_ext(output: *mut Value, bytes: &[u8]) -> Result<()> {
    set_buffer(output, TYPE_TAG, 0, bytes)
}

fn read_value(value: &Value) -> Result<Vec<u8>> {
    if value.tag != TYPE_TAG {
        return Err(Error::new("42804", "expected fts.vector"));
    }
    let buffer = unsafe { value.value.buffer };
    if buffer.ptr.is_null() && buffer.len != 0 {
        return Err(Error::new("XX000", "invalid fts.vector buffer"));
    }
    Ok(if buffer.len == 0 { Vec::new() } else {
        unsafe { std::slice::from_raw_parts(buffer.ptr, buffer.len) }.to_vec()
    })
}

unsafe extern "C" fn type_input(
    bytes: *const u8, len: usize, output: *mut Value, error: *mut ErrorBuffer, _state: *mut c_void,
) -> i32 {
    let result = (|| {
        if bytes.is_null() && len != 0 { return Err(Error::new("22P02", "invalid fts.vector input")); }
        let text = std::str::from_utf8(if len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(bytes, len) } })
            .map_err(|_| Error::new("22P02", "invalid UTF-8 fts.vector input"))?;
        set_ext(output, &normalize(text))
    })();
    match result {
        Ok(()) => 0,
        Err(value) => { write_error(error, &value); -1 }
    }
}

unsafe extern "C" fn type_output(
    value: *const Value, output: *mut Value, error: *mut ErrorBuffer, _state: *mut c_void,
) -> i32 {
    let result = (|| {
        if value.is_null() { return Err(Error::new("XX000", "invalid fts.vector value")); }
        let body = terms(&read_value(unsafe { &*value })?).join(" ");
        set_buffer(output, TEXT, 25, format!("VECTOR({body})").as_bytes())
    })();
    match result {
        Ok(()) => 0,
        Err(value) => { write_error(error, &value); -1 }
    }
}

unsafe extern "C" fn type_send(
    value: *const Value, output: *mut Value, error: *mut ErrorBuffer, _state: *mut c_void,
) -> i32 {
    let result = (|| {
        if value.is_null() { return Err(Error::new("XX000", "invalid fts.vector value")); }
        set_buffer(output, BYTES, 17, &read_value(unsafe { &*value })?)
    })();
    match result {
        Ok(()) => 0,
        Err(value) => { write_error(error, &value); -1 }
    }
}

unsafe extern "C" fn type_recv(
    bytes: *const u8, len: usize, output: *mut Value, error: *mut ErrorBuffer, _state: *mut c_void,
) -> i32 {
    let result = (|| {
        if bytes.is_null() && len != 0 { return Err(Error::new("XX000", "invalid fts.vector binary")); }
        let value = if len == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(bytes, len) }.to_vec() };
        set_ext(output, &value)
    })();
    match result {
        Ok(()) => 0,
        Err(value) => { write_error(error, &value); -1 }
    }
}

unsafe extern "C" fn type_compare(
    left: *const Value, right: *const Value, result: *mut i32, error: *mut ErrorBuffer, _state: *mut c_void,
) -> i32 {
    let outcome = (|| {
        if left.is_null() || right.is_null() || result.is_null() { return Err(Error::new("XX000", "invalid fts.vector comparison")); }
        let left = read_value(unsafe { &*left })?;
        let right = read_value(unsafe { &*right })?;
        unsafe { *result = left.cmp(&right) as i32; }
        Ok(())
    })();
    match outcome {
        Ok(()) => 0,
        Err(value) => { write_error(error, &value); -1 }
    }
}

unsafe extern "C" fn fts_vector(
    args: *const Value, nargs: usize, result: *mut Value, error: *mut ErrorBuffer, _state: *mut c_void,
) -> i32 {
    let outcome = catch_function(|| {
        let text: String = decode_arg(args, nargs, 0)?;
        set_ext(result, &normalize(&text))
    });
    match outcome { Ok(()) => 0, Err(value) => { write_error(error, &value); -1 } }
}

unsafe extern "C" fn fts_match(
    args: *const Value, nargs: usize, result: *mut Value, error: *mut ErrorBuffer, _state: *mut c_void,
) -> i32 {
    let outcome = catch_function(|| {
        if args.is_null() || nargs != 2 { return Err(Error::new("22023", "fts_match expects two arguments")); }
        let values = unsafe { std::slice::from_raw_parts(args, nargs) };
        let vector_bytes = read_value(&values[0])?;
        let vector = terms(&vector_bytes);
        let query: String = String::decode(&values[1])?;
        let wanted_bytes = normalize(&query);
        let wanted = terms(&wanted_bytes);
        encode_result(!wanted.is_empty() && wanted.iter().all(|term| vector.binary_search(term).is_ok()), result)
    });
    match outcome { Ok(()) => 0, Err(value) => { write_error(error, &value); -1 } }
}

unsafe extern "C" fn fts_rank(
    args: *const Value, nargs: usize, result: *mut Value, error: *mut ErrorBuffer, _state: *mut c_void,
) -> i32 {
    let outcome = catch_function(|| {
        if args.is_null() || nargs != 2 { return Err(Error::new("22023", "fts_rank expects two arguments")); }
        let values = unsafe { std::slice::from_raw_parts(args, nargs) };
        let vector_bytes = read_value(&values[0])?;
        let vector = terms(&vector_bytes);
        let query: String = String::decode(&values[1])?;
        let wanted_bytes = normalize(&query);
        let wanted = terms(&wanted_bytes);
        let rank = if wanted.is_empty() { 0.0 } else {
            wanted.iter().filter(|term| vector.binary_search(term).is_ok()).count() as f64 / wanted.len() as f64
        };
        encode_result(rank, result)
    });
    match outcome { Ok(()) => 0, Err(value) => { write_error(error, &value); -1 } }
}

static TYPE: TypeDefinition = TypeDefinition {
    size: std::mem::size_of::<TypeDefinition>() as u32,
    name: VECTOR_NAME.as_ptr().cast(),
    name_len: 6,
    width: 0,
    input: Some(type_input),
    output: Some(type_output),
    send: Some(type_send),
    recv: Some(type_recv),
    compare: Some(type_compare),
    encode_key: Some(type_send),
    state: std::ptr::null_mut(),
};

static VECTOR_TEXT_TYPES: [u32; 1] = [TEXT];
struct NamePointers<const N: usize>([*const c_char; N]);
unsafe impl<const N: usize> Sync for NamePointers<N> {}
static VECTOR_TEXT_VECTOR_NAMES: NamePointers<2> = NamePointers([VECTOR_NAME.as_ptr().cast(), TEXT_NAME.as_ptr().cast()]);
static TEXT_NAMES: NamePointers<1> = NamePointers([TEXT_NAME.as_ptr().cast()]);
static NO_TYPES: [u32; 0] = [];
static FTS_VECTOR: [u8; 11] = *b"fts_vector\0";
static FTS_MATCH: [u8; 10] = *b"fts_match\0";
static FTS_RANK: [u8; 9] = *b"fts_rank\0";

static VECTOR_DEF: FunctionDefinition = FunctionDefinition {
    size: std::mem::size_of::<FunctionDefinition>() as u32, name: FTS_VECTOR.as_ptr().cast(), name_len: 10,
    arg_count: 1, arg_types: VECTOR_TEXT_TYPES.as_ptr(), return_type: 0, flags: 0, call: fts_vector, state: std::ptr::null_mut(),
    arg_type_names: TEXT_NAMES.0.as_ptr(), return_type_name: VECTOR_NAME.as_ptr().cast(),
};
static MATCH_DEF: FunctionDefinition = FunctionDefinition {
    size: std::mem::size_of::<FunctionDefinition>() as u32, name: FTS_MATCH.as_ptr().cast(), name_len: 9,
    arg_count: 2, arg_types: NO_TYPES.as_ptr(), return_type: BOOL, flags: 0, call: fts_match, state: std::ptr::null_mut(),
    arg_type_names: VECTOR_TEXT_VECTOR_NAMES.0.as_ptr(), return_type_name: std::ptr::null(),
};
static RANK_DEF: FunctionDefinition = FunctionDefinition {
    size: std::mem::size_of::<FunctionDefinition>() as u32, name: FTS_RANK.as_ptr().cast(), name_len: 8,
    arg_count: 2, arg_types: NO_TYPES.as_ptr(), return_type: FLOAT8, flags: 0, call: fts_rank, state: std::ptr::null_mut(),
    arg_type_names: VECTOR_TEXT_VECTOR_NAMES.0.as_ptr(), return_type_name: std::ptr::null(),
};

#[unsafe(no_mangle)]
pub extern "C" fn amphi_abi_version() -> u32 { ABI_V1 }

#[unsafe(no_mangle)]
pub extern "C" fn amphi_extension_init(host: *const Host, loader: *mut Loader) -> i32 {
    if register_type(host, loader, &TYPE) != 0 { return -1; }
    register_functions(host, loader, &[VECTOR_DEF, MATCH_DEF, RANK_DEF])
}
