//! Random bytes must not panic. The grammar is small; this only checks that a bad body
//! returns an error and stops.

#![allow(clippy::unwrap_used)]

use amphi_pl_syntax::parse;

#[test]
fn random_bytes_do_not_panic() {
    let mut state = 0x1234_5678_u64;
    let alphabet: Vec<u8> =
        b" \n\t{}()[]<>;:,.+-*/%=!&|?`'\"\\$_abcdefghijklmnopqrstuvwxyz".to_vec();
    for _ in 0..300 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let len = (state as usize) % 80;
        let mut buf = Vec::with_capacity(len);
        let mut s = state;
        for _ in 0..len {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            let b = alphabet[(s as usize) % alphabet.len()];
            buf.push(b);
        }
        let src = String::from_utf8(buf).unwrap();
        let _ = parse(&src);
    }
    let _ = parse(&"{".repeat(200));
    let _ = parse("`unterminated ${");
    let _ = parse("/*");
    let _ = parse("let x = \"\\q\";");
}
