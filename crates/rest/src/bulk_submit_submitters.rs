//! The submitter Identifiers each authenticated client may use on
//! `$bulk-submit` (`HFS_BULK_SUBMIT_SUBMITTERS`, #2701).
//!
//! A submission is keyed on the submitter Identifier and `submissionId` from
//! the request body. Without this mapping any client holding
//! `system/bulk-submit` can name another Data Provider's submitter and claim
//! its key first. With it, a kick-off or status kick-off naming a submitter
//! the client is not mapped to is refused before any submission is looked up
//! or created.

/// Clients mapped to the submitter Identifiers they may use, parsed from
/// comma-separated `client=system|value` entries. The client is the access
/// token's `sub`, the identity that owns the submissions it creates. A client
/// listed in several entries may use every Identifier listed for it.
///
/// An Identifier matches when its `system` and `value` are equal to the
/// entry's, byte for byte. `client=|value` is an Identifier without a
/// `system`; an empty `system` in the request is treated the same way, as it
/// is in the submission key. The `|` that separates them is the first one, so
/// a value may itself contain `|`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubmitterClients {
    bindings: Vec<(String, Vec<(String, String)>)>,
}

impl SubmitterClients {
    /// Parses `client=system|value` entries. An entry with no client, no `|`
    /// or no value is refused.
    pub fn parse<S: AsRef<str>>(entries: impl IntoIterator<Item = S>) -> Result<Self, String> {
        let mut bindings: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for entry in entries {
            let entry = entry.as_ref().trim();
            if entry.is_empty() {
                continue;
            }
            let (client, identifier) = entry
                .split_once('=')
                .ok_or_else(|| format!("'{entry}' is not client=system|value"))?;
            let client = client.trim();
            if client.is_empty() {
                return Err(format!("'{entry}' names no client"));
            }
            let (system, value) = identifier.split_once('|').ok_or_else(|| {
                format!(
                    "'{entry}' names no submitter system|value (write {client}=|value for an \
                     Identifier without a system)"
                )
            })?;
            let (system, value) = (system.trim().to_string(), value.trim().to_string());
            if value.is_empty() {
                return Err(format!("'{entry}' names no submitter value"));
            }
            let identifier = (system, value);
            match bindings.iter_mut().find(|(listed, _)| listed == client) {
                Some((_, listed)) => {
                    if !listed.contains(&identifier) {
                        listed.push(identifier);
                    }
                }
                None => bindings.push((client.to_string(), vec![identifier])),
            }
        }
        Ok(Self { bindings })
    }

    /// `true` when no client is mapped.
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Whether `client` may use the submitter Identifier `system|value`.
    pub fn permits(&self, client: &str, system: Option<&str>, value: &str) -> bool {
        let system = system.unwrap_or("");
        self.bindings.iter().any(|(listed, identifiers)| {
            listed == client
                && identifiers
                    .iter()
                    .any(|(s, v)| s.as_str() == system && v.as_str() == value)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_entries_and_merges_a_client_listed_twice() {
        let map = SubmitterClients::parse([
            " client-a = http://ehr|ehr-1 ",
            "client-a=http://ehr|ehr-2",
            "",
            "client-b=|lab",
            "client-c=urn:x|a|b",
        ])
        .unwrap();
        assert!(!map.is_empty());
        assert!(map.permits("client-a", Some("http://ehr"), "ehr-1"));
        assert!(map.permits("client-a", Some("http://ehr"), "ehr-2"));
        assert!(map.permits("client-b", None, "lab"));
        assert!(map.permits("client-b", Some(""), "lab"));
        assert!(map.permits("client-c", Some("urn:x"), "a|b"));
    }

    #[test]
    fn matches_client_system_and_value_exactly() {
        let map = SubmitterClients::parse(["client-a=http://ehr|ehr-1"]).unwrap();
        assert!(!map.permits("client-b", Some("http://ehr"), "ehr-1"));
        assert!(!map.permits("Client-A", Some("http://ehr"), "ehr-1"));
        assert!(!map.permits("client-a", Some("http://ehr/"), "ehr-1"));
        assert!(!map.permits("client-a", None, "ehr-1"));
        assert!(!map.permits("client-a", Some("http://ehr"), "EHR-1"));
    }

    #[test]
    fn an_unset_map_is_empty() {
        let map = SubmitterClients::parse(Vec::<String>::new()).unwrap();
        assert!(map.is_empty());
        assert!(!map.permits("client-a", Some("http://ehr"), "ehr-1"));
    }

    #[test]
    fn refuses_malformed_entries() {
        for (entry, reason) in [
            ("client-a", "is not client=system|value"),
            ("=http://ehr|ehr-1", "names no client"),
            ("client-a=ehr-1", "names no submitter system|value"),
            ("client-a=http://ehr|", "names no submitter value"),
        ] {
            let err = SubmitterClients::parse([entry]).unwrap_err();
            assert!(err.contains(reason), "{entry}: {err}");
        }
    }
}
