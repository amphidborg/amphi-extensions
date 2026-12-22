//! Size and depth limits. A body at the limit has to parse inside the test thread's stack;
//! one past the limit is a dedicated error, not a panic.

#![allow(clippy::unwrap_used)]

use amphi_pl_syntax::{ErrorKind, ParseOptions, parse, parse_with};

#[test]
fn nesting_past_the_limit_is_rejected() {
    let ok = format!("{}1{}", "transaction {".repeat(64), "}".repeat(64));
    assert!(parse(&ok).is_ok(), "{}", parse(&ok).unwrap_err());
    let deep = format!("{}1{}", "transaction {".repeat(5000), "}".repeat(5000));
    let e = parse(&deep).unwrap_err();
    assert_eq!(e.kind, ErrorKind::TooDeep);
    assert_eq!(e.sqlstate(), "54001");
    assert!(e.message.contains("limit 1000"), "{}", e.message);
}

#[test]
fn plus_chains_are_bounded() {
    let src = format!("let x = 1{};", " + 1".repeat(5000));
    assert_eq!(parse(&src).unwrap_err().kind, ErrorKind::TooDeep);
}

#[test]
fn unary_chains_are_bounded() {
    let src = format!("let x = {}1;", "!".repeat(5000));
    assert_eq!(parse(&src).unwrap_err().kind, ErrorKind::TooDeep);
}

#[test]
fn paren_chains_are_bounded() {
    let src = format!("let x = {}1{};", "(".repeat(5000), ")".repeat(5000));
    assert_eq!(parse(&src).unwrap_err().kind, ErrorKind::TooDeep);
}

#[test]
fn call_chains_are_bounded() {
    let src = format!("let x = {}1{};", "f(".repeat(5000), ")".repeat(5000));
    assert_eq!(parse(&src).unwrap_err().kind, ErrorKind::TooDeep);
}

#[test]
fn cast_chains_are_bounded() {
    let src = format!("let x = a{};", " as int".repeat(5000));
    assert_eq!(parse(&src).unwrap_err().kind, ErrorKind::TooDeep);
}

#[test]
fn custom_depth_limit() {
    let opts = ParseOptions {
        max_depth: 4,
        ..ParseOptions::default()
    };
    assert!(parse_with("let x = (1);", &opts).is_ok());
    assert_eq!(
        parse_with("let x = (((((1)))));", &opts).unwrap_err().kind,
        ErrorKind::TooDeep
    );
}

#[test]
fn size_limit() {
    let opts = ParseOptions {
        max_len: 8,
        ..ParseOptions::default()
    };
    assert!(parse_with("let x=1;", &opts).is_ok());
    let e = parse_with("let x = 1;", &opts).unwrap_err();
    assert_eq!(e.kind, ErrorKind::TooLong);
    assert_eq!(e.sqlstate(), "54000");
    assert!(e.render("x").starts_with("ERROR:  program is too long"));
}
