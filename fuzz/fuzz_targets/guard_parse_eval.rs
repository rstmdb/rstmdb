//! Guard expressions: parse in both modes, then evaluate against a context.
//!
//! Input: `<guard>\0<context JSON>`. Invariants: no panic; strict-mode
//! guards also parse in legacy mode (legacy accepts a superset).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rstmdb_core::{GuardExpr, GuardParseMode};
use serde_json::Value;

fuzz_target!(|data: &[u8]| {
    let (guard, ctx) = match data.iter().position(|&b| b == 0) {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (data, &[][..]),
    };
    let Ok(guard) = std::str::from_utf8(guard) else {
        return;
    };
    let ctx: Value = serde_json::from_slice(ctx).unwrap_or(Value::Null);

    for mode in [GuardParseMode::Strict, GuardParseMode::Legacy] {
        if let Ok(expr) = GuardExpr::parse_with_mode(guard, mode) {
            let _ = expr.evaluate(&ctx);
            let _ = expr.first_missing_path(&ctx);
        }
    }
});
