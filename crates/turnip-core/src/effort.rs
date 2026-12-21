//! Provider/model-specific reasoning-effort values accepted on the wire.

use serde::{Deserialize, Serialize};

/// The set of effort levels a model accepts. `known` distinguishes an
/// explicitly empty set from absent metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffortSet {
    pub values: Vec<String>,
    pub known: bool,
}

impl EffortSet {
    pub fn from_values<'a>(values: impl Iterator<Item = &'a str>) -> Self {
        let mut set = EffortSet {
            known: true,
            ..Default::default()
        };
        for value in values {
            set.add(value);
        }
        set
    }

    /// Add `level` unless it is empty or a duplicate. The set becomes known
    /// even when the value is rejected. Returns true when stored.
    pub fn add(&mut self, level: &str) -> bool {
        self.known = true;
        if level.is_empty() || self.values.iter().any(|v| v == level) {
            return false;
        }
        self.values.push(level.to_string());
        true
    }

    pub fn has(&self, level: &str) -> bool {
        self.values.iter().any(|v| v == level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(values: &[&str]) -> EffortSet {
        EffortSet::from_values(values.iter().copied())
    }

    #[test]
    fn matches_exact_values_only() {
        let s = set(&["low", "medium", "high"]);
        assert!(s.has("medium"));
        assert!(!s.has("xhigh"));
        assert!(!s.has("bogus"));
    }

    #[test]
    fn empty_set_has_nothing() {
        let s = set(&[]);
        assert!(s.known);
        assert!(!s.has("high"));
    }

    #[test]
    fn custom_vocabulary_matches_exactly() {
        let s = set(&["turbo", "eco"]);
        assert!(s.has("turbo"));
        assert!(!s.has("high"));
    }
}
