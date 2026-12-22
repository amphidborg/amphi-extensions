//! What a relation kind offers the language (`docs/spec/plamphi-plano.md`, section 7).
//!
//! Why: the checker must not grow a `match` on table, queue, and memory. The kind's owner
//! fills this table. An empty slice means the kind has no operations yet, which is itself
//! the answer the checker reports.
//!
//! Where it fits: [`capabilities`] is the only place that names [`RelKind`]. The checker
//! looks an operation up by name and reads the effect. `Transacional` is what makes
//! `afterCommit` warn; the checker never asks "is this a table?".

use crate::RelKind;

/// How an operation participates in a transaction. The checker uses the class, not the kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Pure,
    Read,
    /// Undone by rollback. Warned about inside `afterCommit`.
    Transactional,
    /// Visible immediately, outside rollback.
    Immediate,
}

/// Which argument rule the checker applies. The SQL text is the shape a later milestone
/// sends to the binder; this milestone only checks the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    /// `get(pk) -> T?`
    Get,
    /// `insert(row) -> T`
    Insert,
    /// `delete(pk) -> bool`
    Delete,
    /// `send(payload) -> void`, available to Queue resources.
    Send,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub name: &'static str,
    pub effect: Effect,
    pub op: OpKind,
    /// Placeholders `{rel}`, `{pk}`, `{cols}`, `{args}` are filled from the OID, never from
    /// text the user wrote.
    pub sql: &'static str,
}

const TABLE: &[Capability] = &[
    Capability {
        name: "get",
        effect: Effect::Read,
        op: OpKind::Get,
        sql: "SELECT * FROM {rel} WHERE {pk} = $1",
    },
    Capability {
        name: "insert",
        effect: Effect::Transactional,
        op: OpKind::Insert,
        sql: "INSERT INTO {rel} ({cols}) VALUES ({args}) RETURNING *",
    },
    Capability {
        name: "delete",
        effect: Effect::Transactional,
        op: OpKind::Delete,
        sql: "DELETE FROM {rel} WHERE {pk} = $1 RETURNING true",
    },
];

const QUEUE: &[Capability] = &[Capability {
    name: "send",
    effect: Effect::Transactional,
    op: OpKind::Send,
    // Queue operations are dispatched through the generic resource host, not SQL text.
    sql: "",
}];

/// The operations of `kind`. Kinds this milestone does not describe return an empty slice.
pub fn capabilities(kind: RelKind) -> &'static [Capability] {
    match kind {
        RelKind::Table => TABLE,
        RelKind::Queue => QUEUE,
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_get_insert_delete() {
        let names: Vec<_> = capabilities(RelKind::Table)
            .iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, ["get", "insert", "delete"]);
        assert!(
            capabilities(RelKind::Table)
                .iter()
                .all(|c| c.sql.contains("$1") || c.name == "insert")
        );
        assert_eq!(capabilities(RelKind::Queue)[0].name, "send");
        assert_eq!(
            capabilities(RelKind::Queue)[0].effect,
            Effect::Transactional
        );
        assert!(capabilities(RelKind::Memory).is_empty());
        assert!(capabilities(RelKind::Collection).is_empty());
    }
}
