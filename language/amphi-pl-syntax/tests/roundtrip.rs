//! text -> AST -> text -> AST is a fixed point. The printer parenthesises every compound
//! expression, so equal output means equal tree shape.

#![allow(clippy::unwrap_used)]

use amphi_pl_syntax::{parse, to_pl};

fn round_trip(src: &str) -> String {
    let p1 = parse(src).unwrap_or_else(|e| panic!("parse {src:?}: {}", e.render(src)));
    let t1 = to_pl(&p1.ast, p1.body);
    let p2 = parse(&t1).unwrap_or_else(|e| panic!("reparse {t1:?}: {}", e.render(&t1)));
    let t2 = to_pl(&p2.ast, p2.body);
    assert_eq!(t1, t2, "not a fixed point for {src:?}");
    t1
}

#[test]
fn canonical_arithmetic() {
    assert_eq!(round_trip("let x = 1 + 2;"), "let x = (1 + 2);\n");
}

#[test]
fn corpus_is_a_fixed_point() {
    for src in CORPUS {
        round_trip(src);
    }
}

const CORPUS: &[&str] = &[
    "",
    "let x = 1;",
    "let x: int = 1;",
    "let x: int?;",
    "const name = \"a\";",
    "const n: decimal = 1.5;",
    "x = 1;",
    "a.b = c;",
    "a[i] = 1;",
    "db[\"meu-recurso\"] = 1;",
    "if (a) {\n    return 1;\n}",
    "if (a) { 1 } else { 2 }",
    "if (a) { 1 } else if (b) { 2 } else { 3 }",
    "while (a) { break; }",
    "for (const row of rows) { continue; }",
    "try { 1 } catch (e) { throw e; }",
    "try { 1 } finally { print(1); }",
    "try { 1 } catch (e) { throw e; } finally { print(e); }",
    "transaction { let x = 1; x }",
    "afterCommit { print(1); }",
    "type Checkout = { id: uuid, note: text? };",
    "type T = int?[];",
    "type U = { a: { b: int }[] };",
    "type V = int[]?;",
    "print(name);",
    "db.orders.insert({ id: 1, note: null });",
    "UPDATE inventory SET quantity = quantity - 1 WHERE product_id = 7;",
    "DELETE FROM inventory WHERE note = 'wait; then';",
    "SELECT value INTO stock FROM inventory WHERE id = wanted;",
    "UPDATE inventory SET value = wanted WHERE id = key RETURNING value INTO stock;",
    "in_transaction();",
    "transaction_level();",
    "let x = (1 + 2) * 3;",
    "let x = a == null;",
    "let x = a ?? b;",
    "let x = (a || b) ?? c;",
    "let x = d.age as int;",
    "let x = -1;",
    "let x = !a;",
    "let x = [1, 2,];",
    "let x = { a, b: 2 };",
    "let x = {};",
    "let x = [];",
    "// comment\nlet x = 1;",
    "/* block */ let x = 1;",
    "let x = 1.5;",
    "let x = 1e10;",
    "let x = .5;",
    "Let = 1;",
    "aftercommit = 1;",
    "let s = sql<orders[]>`select ${id}`;",
    "let s = sql`plain`;",
    "let s = sql<int>`a\\`b ${x + 1}`;",
    "for (const row of sql<orders[]>`select ${id}`) { row }",
    "let x = f(1, 2,);",
    "let x = a.b.c(1)[i];",
    "return;",
    "return { id: 1, note: null };",
    "return query SELECT id, name FROM products WHERE active = true;",
    "return query SELECT id FROM products WHERE id = $1;",
    "throw \"no\";",
    "let x = (a && b) || c;",
    "let x = public.mytype;",
    "let x: public.mytype?[] = null;",
    ";;;",
    "1 + 2",
];
