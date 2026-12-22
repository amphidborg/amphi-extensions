//! Reserved words, matched exactly, including case (`docs/spec/plamphi-plano.md`, section 4).
//!
//! Why: `afterCommit` is a keyword and `aftercommit` is a name. Folding, the way SQL does it,
//! would make that distinction impossible. `db`, `sql` and `print` are deliberately absent:
//! they are ordinary names that the checker treats specially at a call, so a local can shadow
//! them.
//!
//! Impact: [`KEYWORDS`] stays sorted by text. Lookup is a binary search, and a test checks
//! the order, because a hand-sorted table is easy to get wrong around `transaction` and
//! `transaction_level`.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Keyword {
    AfterCommit,
    As,
    Break,
    Catch,
    Const,
    Continue,
    Else,
    False,
    Finally,
    For,
    If,
    InTransaction,
    Let,
    Null,
    Of,
    Return,
    Throw,
    Transaction,
    TransactionLevel,
    True,
    Try,
    Type,
    While,
}

/// `(text, keyword)`, sorted by `text`.
pub static KEYWORDS: &[(&str, Keyword)] = &[
    ("afterCommit", Keyword::AfterCommit),
    ("as", Keyword::As),
    ("break", Keyword::Break),
    ("catch", Keyword::Catch),
    ("const", Keyword::Const),
    ("continue", Keyword::Continue),
    ("else", Keyword::Else),
    ("false", Keyword::False),
    ("finally", Keyword::Finally),
    ("for", Keyword::For),
    ("if", Keyword::If),
    ("in_transaction", Keyword::InTransaction),
    ("let", Keyword::Let),
    ("null", Keyword::Null),
    ("of", Keyword::Of),
    ("return", Keyword::Return),
    ("throw", Keyword::Throw),
    ("transaction", Keyword::Transaction),
    ("transaction_level", Keyword::TransactionLevel),
    ("true", Keyword::True),
    ("try", Keyword::Try),
    ("type", Keyword::Type),
    ("while", Keyword::While),
];

/// Longest keyword, in bytes. Longer words skip the search.
pub const MAX_KEYWORD_LEN: usize = 17;

pub fn lookup(word: &[u8]) -> Option<Keyword> {
    if word.len() > MAX_KEYWORD_LEN {
        return None;
    }
    let i = KEYWORDS
        .binary_search_by(|e| e.0.as_bytes().cmp(word))
        .ok()?;
    KEYWORDS.get(i).map(|e| e.1)
}

impl Keyword {
    pub fn text(self) -> &'static str {
        KEYWORDS.iter().find(|e| e.1 == self).map_or("", |e| e.0)
    }

    /// `in_transaction()` and `transaction_level()` are calls, not values.
    pub fn is_builtin_call(self) -> bool {
        matches!(self, Keyword::InTransaction | Keyword::TransactionLevel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_the_longest_fits_the_cap() {
        let mut prev = "";
        let mut max = 0;
        for (text, kw) in KEYWORDS {
            assert!(*text > prev, "{text} is out of order after {prev}");
            assert_eq!(lookup(text.as_bytes()), Some(*kw));
            max = max.max(text.len());
            prev = text;
        }
        assert!(max <= MAX_KEYWORD_LEN);
        assert_eq!(lookup(b"Let"), None);
        assert_eq!(lookup(b"aftercommit"), None);
    }
}
