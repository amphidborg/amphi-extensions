//! Syntax errors point at the token and render a caret, the same way SQL errors do.

#![allow(clippy::unwrap_used)]

use amphi_pl_syntax::{ErrorKind, parse};

fn render(src: &str) -> String {
    match parse(src) {
        Ok(_) => panic!("expected an error for {src:?}"),
        Err(e) => e.render(src),
    }
}

#[test]
fn keyword_typo_is_hinted() {
    let src = "retrun 1;";
    let e = parse(src).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Syntax);
    assert!(
        e.render(src).contains("Did you mean \"return\"?"),
        "{}",
        e.render(src)
    );
}

#[test]
fn end_of_input() {
    let src = "let x =";
    assert_eq!(
        render(src),
        "ERROR:  syntax error at end of input\nLINE 1: let x =\n               ^\n"
    );
}

#[test]
fn chained_comparison_and_nullish_mix() {
    let cmp = parse("let x = a == b == c;").unwrap_err();
    assert!(
        cmp.message.contains("chained comparison"),
        "{}",
        cmp.message
    );
    let mix = parse("let x = a ?? b || c;").unwrap_err();
    assert!(mix.message.contains("parentheses"), "{}", mix.message);
    assert!(parse("let x = (a || b) ?? c;").is_ok());
}

#[test]
fn dollar_parameter_is_refused_in_a_body() {
    // `$1` is a token of its own, for SQL text; the body has no use for it.
    let e = parse("let x = $1;").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Syntax);
    assert_eq!(e.sqlstate(), "42601");
    // A `$` that is not a parameter is not a token at all.
    let e = parse("let x = $y;").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Lexical);
}

#[test]
fn unterminated_string_and_comment() {
    assert_eq!(
        parse("let x = \"abc;").unwrap_err().kind,
        ErrorKind::Lexical
    );
    assert_eq!(parse("/* never").unwrap_err().kind, ErrorKind::Lexical);
    assert_eq!(parse("let x = `abc").unwrap_err().kind, ErrorKind::Lexical);
}

#[test]
fn try_without_handler() {
    let e = parse("try { 1 }").unwrap_err();
    assert!(e.message.contains("catch"), "{}", e.message);
}

#[test]
fn builtin_call_needs_parentheses() {
    let e = parse("let x = in_transaction;").unwrap_err();
    let hint = e.hint.as_deref().unwrap_or("");
    assert!(hint.contains("in_transaction()"), "{e:?}");
}

#[test]
fn reserved_word_is_not_a_name() {
    assert!(parse("let let = 1;").is_err());
    assert!(parse("let null = 1;").is_err());
}

#[test]
fn multi_line_caret_counts_characters() {
    let src = "let x =\n    1 +\n    ;\n";
    let e = parse(src).unwrap_err();
    assert_eq!(e.line_col(src), (3, 5));
    assert_eq!(e.sqlstate(), "42601");
    let src2 = "let ç = ;";
    let e2 = parse(src2).unwrap_err();
    // "let ç = " is 8 characters, 9 bytes; the error is the semicolon.
    assert_eq!(e2.position(src2), 9);
}
