use amphi_sdk::prelude::*;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI64, Ordering};

static EVENTS: AtomicI64 = AtomicI64::new(0);

amphi_function!(audit_event_count, pub fn audit_event_count() -> Int8 {
    Ok(EVENTS.load(Ordering::Acquire))
});

extern "C" fn on_audit(_ctx: *mut c_void, payload: *const c_void, _state: *mut c_void) -> i32 {
    if amphi_sdk::audit_kind(payload).is_some() {
        EVENTS.fetch_add(1, Ordering::AcqRel);
    }
    0
}

amphi_hook!(audit_hook, "amphi.audit", 1, super::on_audit);

amphi_extension!(
    functions = [audit_event_count::DEFINITION],
    hooks = [audit_hook],
);
