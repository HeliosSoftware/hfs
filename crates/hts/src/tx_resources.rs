//! Index of the ValueSets a request supplies as `tx-resource` parameters.

use serde_json::Value;
use std::collections::HashMap;

/// The `tx-resource` ValueSets of one request, by canonical URL.
#[derive(Default)]
pub(crate) struct TxValueSets<'a> {
    /// First ValueSet per (url, version).
    by_version: HashMap<(&'a str, &'a str), &'a Value>,
    /// Highest-versioned ValueSet per url.
    by_url: HashMap<&'a str, &'a Value>,
    /// ValueSets supplied, with or without a url.
    #[cfg(feature = "sqlite")]
    pub(crate) count: usize,
}

impl<'a> TxValueSets<'a> {
    pub(crate) fn new(tx_resources: &'a [Value]) -> Self {
        let mut index = Self::default();
        for r in tx_resources {
            if r["resourceType"].as_str() != Some("ValueSet") {
                continue;
            }
            #[cfg(feature = "sqlite")]
            {
                index.count += 1;
            }
            let Some(url) = r["url"].as_str() else {
                continue;
            };
            let version = r["version"].as_str();
            if let Some(version) = version {
                index.by_version.entry((url, version)).or_insert(r);
            }
            // The highest version wins, as `resolve_value_set_versioned`
            // orders the stored rows; the first one on a tie.
            index
                .by_url
                .entry(url)
                .and_modify(|best| {
                    if version.is_some_and(|v| v > best["version"].as_str().unwrap_or("")) {
                        *best = r;
                    }
                })
                .or_insert(r);
        }
        index
    }

    /// The ValueSet with this url. A `version` must match exactly: handing
    /// back another version silently produces wrong expansion codes.
    pub(crate) fn get(&self, url: &str, version: Option<&str>) -> Option<&'a Value> {
        match version {
            Some(version) => self.by_version.get(&(url, version)),
            None => self.by_url.get(url),
        }
        .copied()
    }
}
