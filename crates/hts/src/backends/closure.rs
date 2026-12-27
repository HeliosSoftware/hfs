//! The parts of `$closure` every backend shares.
//!
//! A closure table is state the server keeps for a client between calls: the
//! concepts the client has sent, each with the ancestors it had when it was
//! added, and the entries (narrower code, broader code) between them, each
//! stamped with the table version that added it. Backends differ only in the
//! SQL that stores this; reading the request, the hierarchy of the
//! `tx-resource` code systems kept with a table, the limits and the
//! ConceptMap built from the stored entries are the same and live here.
//!
//! An entry is kept in the answer as two positions into its group's codes,
//! four bytes each, and the answer is serialized from those positions
//! (#3506).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::error::HtsError;
use crate::types::{ClosureGroup, ClosureRequest, CodingConcept};

/// Most `target` entries one `$closure` answer may hold, summed over every
/// code system. Related codes pair off quadratically, so the answer is
/// bounded by its own size rather than by the number of codes.
pub(crate) const MAX_CLOSURE_TARGETS: usize = 50_000;

/// Most closure tables the server keeps at once.
pub(crate) const MAX_CLOSURE_TABLES: usize = 1_000;

/// Most concepts one closure table may hold.
pub(crate) const MAX_CLOSURE_TABLE_CONCEPTS: usize = 10_000;

/// Most entries one closure table may hold.
pub(crate) const MAX_CLOSURE_TABLE_ENTRIES: usize = 250_000;

/// Most ancestors kept for the concepts of one closure table, summed over
/// its concepts.
pub(crate) const MAX_CLOSURE_TABLE_ANCESTORS: usize = 1_000_000;

/// Most ancestors the concepts of one request may have between them.
pub(crate) const MAX_CLOSURE_REQUEST_ANCESTORS: usize = 250_000;

/// Most bytes of `tx-resource` code systems kept with one closure table.
pub(crate) const MAX_CLOSURE_RESOURCE_BYTES: usize = 5 * 1024 * 1024;

/// Longest closure table name, in characters.
pub(crate) const MAX_CLOSURE_NAME_CHARS: usize = 64;

/// The concepts of one code system that a closure build found to be their
/// own descendants: the stored hierarchy has a cycle through each of them.
///
/// A cycle is bad data: a concept nested in one that names it as its
/// `parent`, two concepts that each state the other as a parent. The edges
/// are kept as the code system states them and the build ends anyway (it
/// visits a concept once per ancestor), so every member of a cycle becomes an
/// ancestor and a descendant of every other one. `$subsumes` then answers
/// `subsumes` for two of them whichever way round they are asked, and each
/// is in an `is-a` on the other. This type only makes the condition visible
/// in the log, once per build.
#[derive(Debug, Default)]
pub(crate) struct HierarchyCycles {
    count: usize,
    /// The first few codes, for the log line.
    sample: Vec<String>,
    last: Option<String>,
}

impl HierarchyCycles {
    const SAMPLE: usize = 10;

    /// `code` is reachable from itself. Called once per edge that leads back
    /// to it, so the same code can come several times in a row.
    pub(crate) fn found(&mut self, code: &str) {
        if self.last.as_deref() == Some(code) {
            return;
        }
        self.last = Some(code.to_owned());
        self.count += 1;
        if self.sample.len() < Self::SAMPLE {
            self.sample.push(code.to_owned());
        }
    }

    /// The number of concepts found on a cycle.
    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// Logs a warning when the build found any.
    pub(crate) fn report(&self, system_id: &str) {
        if self.count > 0 {
            tracing::warn!(
                system_id,
                concepts_on_a_cycle = self.count,
                sample = ?self.sample,
                "The hierarchy of this code system has a cycle: each of these concepts is its \
                 own ancestor. Subsumption between the concepts of a cycle holds both ways \
                 until the code system is corrected"
            );
        }
    }
}

/// What one `$closure` request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClosureCall {
    /// Delete the table.
    Dispose,
    /// Create the table, emptying one of that name, then add the request's
    /// concepts if it has any.
    Initialise,
    /// Return every entry added after this version.
    Resync(String),
    /// Add the request's concepts to the table.
    Add,
}

impl ClosureCall {
    /// Reads what `req` asks for.
    ///
    /// Returns [`HtsError::InvalidRequest`] for a name the server does not
    /// accept and for parameters that do not go together.
    pub(crate) fn of(req: &ClosureRequest) -> Result<Self, HtsError> {
        check_name(&req.name)?;
        let invalid = |message: &str| Err(HtsError::InvalidRequest(message.to_string()));
        if req.dispose {
            if !req.concept.is_empty()
                || req.version.is_some()
                || req.reset
                || !req.tx_resources.is_empty()
            {
                return invalid("$closure: dispose cannot be combined with other parameters");
            }
            return Ok(Self::Dispose);
        }
        if req.version.is_some() && !req.concept.is_empty() {
            return invalid("$closure: send either concept or version, not both");
        }
        if req.version.is_some() && req.reset {
            return invalid("$closure: reset cannot be combined with version");
        }
        match &req.version {
            _ if req.reset => Ok(Self::Initialise),
            None if req.concept.is_empty() => Ok(Self::Initialise),
            _ if !req.tx_resources.is_empty() => invalid(
                "$closure: tx-resource is accepted only when the closure table is initialised",
            ),
            Some(version) => Ok(Self::Resync(version.clone())),
            None => Ok(Self::Add),
        }
    }
}

/// A closure table name is 1 to [`MAX_CLOSURE_NAME_CHARS`] characters, none
/// of them whitespace or a control character.
fn check_name(name: &str) -> Result<(), HtsError> {
    let length = name.chars().count();
    if length == 0
        || length > MAX_CLOSURE_NAME_CHARS
        || name.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(HtsError::InvalidRequest(format!(
            "invalid closure name: it must be 1 to {MAX_CLOSURE_NAME_CHARS} characters \
             without whitespace or control characters"
        )));
    }
    Ok(())
}

/// The error for a call on a table that was never initialised, or has been
/// disposed of.
pub(crate) fn unknown_table(name: &str) -> HtsError {
    HtsError::NotFound(format!(
        "closure table \"{name}\" has not been initialised; \
         initialise it with a $closure request that carries only its name"
    ))
}

/// The error for an add that finds the table replaced since it was read.
pub(crate) fn table_replaced(name: &str) -> HtsError {
    HtsError::Conflict(format!(
        "closure table \"{name}\" was initialised again while this request was being answered"
    ))
}

/// The version a resync starts from: a whole number from 0 to the table's
/// `current` version.
pub(crate) fn resync_version(raw: &str, name: &str, current: u64) -> Result<u64, HtsError> {
    let raw = raw.trim();
    match raw.parse::<u64>() {
        Ok(version) if version <= current && raw.bytes().all(|b| b.is_ascii_digit()) => Ok(version),
        _ => Err(HtsError::InvalidRequest(format!(
            "$closure: version must be a whole number from 0 to {current}, \
             the version of closure table \"{name}\""
        ))),
    }
}

/// The `tx-resource` code systems of an initialising request as the JSON text
/// kept with the table. Resources that are not a CodeSystem with a `url` have
/// no part in `$closure` and are dropped.
///
/// Returns [`HtsError::TooCostly`] past [`MAX_CLOSURE_RESOURCE_BYTES`].
pub(crate) fn stored_resources(resources: &[Value]) -> Result<Vec<String>, HtsError> {
    let mut stored = Vec::new();
    let mut bytes = 0usize;
    for resource in resources.iter().filter(|r| is_code_system(r)) {
        let text = resource.to_string();
        bytes = bytes.saturating_add(text.len());
        if bytes > MAX_CLOSURE_RESOURCE_BYTES {
            return Err(HtsError::TooCostly(format!(
                "$closure keeps at most {MAX_CLOSURE_RESOURCE_BYTES} bytes of tx-resource \
                 code systems with a closure table"
            )));
        }
        stored.push(text);
    }
    Ok(stored)
}

fn is_code_system(resource: &Value) -> bool {
    resource.get("resourceType").and_then(Value::as_str) == Some("CodeSystem")
        && resource
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| !url.is_empty())
}

/// The hierarchies of the `tx-resource` code systems kept with a closure
/// table, by code system URL: for each code, its direct parents.
///
/// The edges are the ones an import of the same resource stores
/// ([`crate::import::bundle_parser::ParsedConcept::edges`]): a concept nested
/// in another, and what the `parent` and `child` properties state.
#[derive(Debug, Default)]
pub(crate) struct TxHierarchies {
    parents: HashMap<String, HashMap<String, Vec<String>>>,
}

impl TxHierarchies {
    /// Reads the code systems among `resources`. Of several with one URL the
    /// first counts; supplements define no hierarchy and are skipped.
    pub(crate) fn from_resources<'a>(resources: impl IntoIterator<Item = &'a Value>) -> Self {
        let mut parents: HashMap<String, HashMap<String, Vec<String>>> = HashMap::new();
        for resource in resources {
            if !is_code_system(resource)
                || resource.get("content").and_then(Value::as_str) == Some("supplement")
            {
                continue;
            }
            let Some(parsed) = crate::import::bundle_parser::parse_code_system_value(resource)
            else {
                continue;
            };
            if parents.contains_key(&parsed.url) {
                continue;
            }
            let mut edges: HashMap<String, Vec<String>> = HashMap::new();
            for (parent, child) in parsed.concepts.iter().flat_map(|c| c.edges()) {
                edges
                    .entry(child.to_owned())
                    .or_default()
                    .push(parent.to_owned());
            }
            // A parent stated more than once counts once. Each list is
            // sorted and deduplicated once here, rather than searched for
            // every parent as it is added: a client can send a concept with
            // as many `parent` properties as the kept bytes allow.
            for above in edges.values_mut() {
                above.sort_unstable();
                above.dedup();
            }
            parents.insert(parsed.url, edges);
        }
        Self { parents }
    }

    /// Reads the code systems from their stored JSON text.
    pub(crate) fn from_stored(stored: &[String]) -> Self {
        let resources: Vec<Value> = stored
            .iter()
            .filter_map(|text| serde_json::from_str(text).ok())
            .collect();
        Self::from_resources(&resources)
    }

    /// The (possibly transitive) ancestors of `code` in the kept code system
    /// with URL `system`, without `code` itself, or `None` when no code
    /// system with that URL is kept with the table.
    pub(crate) fn ancestors(&self, system: &str, code: &str) -> Option<Vec<String>> {
        let edges = self.parents.get(system)?;
        let mut seen: HashSet<&str> = HashSet::new();
        let mut found = Vec::new();
        let mut pending: Vec<&str> = vec![code];
        while let Some(next) = pending.pop() {
            for parent in edges.get(next).into_iter().flatten() {
                if parent != code && seen.insert(parent.as_str()) {
                    found.push(parent.clone());
                    pending.push(parent.as_str());
                }
            }
        }
        Some(found)
    }
}

/// The distinct concepts of a request, in first-seen order.
pub(crate) fn distinct_concepts(concepts: &[CodingConcept]) -> Vec<(&str, &str)> {
    let mut seen = HashSet::with_capacity(concepts.len());
    concepts
        .iter()
        .map(|concept| (concept.system.as_str(), concept.code.as_str()))
        .filter(|key| seen.insert(*key))
        .collect()
}

/// One concept of a request with the ancestors it has in its code system.
#[derive(Debug)]
pub(crate) struct ConceptAncestors {
    pub(crate) system: String,
    pub(crate) code: String,
    /// Every (possibly transitive) ancestor, once, without the code itself.
    pub(crate) ancestors: Vec<String>,
}

/// Running count of the ancestors the concepts of one request have, checked
/// as each concept's ancestors are loaded.
#[derive(Debug, Default)]
pub(crate) struct AncestorBudget {
    used: usize,
}

impl AncestorBudget {
    /// Counts `ancestors` more. Returns [`HtsError::TooCostly`] once the
    /// request's total passes [`MAX_CLOSURE_REQUEST_ANCESTORS`].
    pub(crate) fn charge(&mut self, ancestors: usize) -> Result<(), HtsError> {
        self.used = self.used.saturating_add(ancestors);
        if self.used > MAX_CLOSURE_REQUEST_ANCESTORS {
            return Err(HtsError::TooCostly(format!(
                "the concepts of this $closure request have more than \
                 {MAX_CLOSURE_REQUEST_ANCESTORS} ancestors between them; \
                 send fewer concepts per request"
            )));
        }
        Ok(())
    }
}

/// What a closure table holds, as counted on its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TableState {
    /// Identifies this table among every table there has been: a table that
    /// is initialised again gets a new one.
    pub(crate) id: i64,
    pub(crate) version: u64,
    pub(crate) concepts: usize,
    pub(crate) ancestors: usize,
    pub(crate) entries: usize,
}

impl TableState {
    /// The table after an add of `concepts` new concepts with `ancestors`
    /// ancestors between them that made `entries` new entries: one version
    /// on.
    ///
    /// Returns [`HtsError::TooCostly`] when the add takes the answer or the
    /// table past a limit; nothing of it may then be kept.
    pub(crate) fn after_add(
        &self,
        name: &str,
        concepts: usize,
        ancestors: usize,
        entries: usize,
    ) -> Result<Self, HtsError> {
        let grown = Self {
            id: self.id,
            version: self.version + 1,
            concepts: self.concepts.saturating_add(concepts),
            ancestors: self.ancestors.saturating_add(ancestors),
            entries: self.entries.saturating_add(entries),
        };
        if entries > MAX_CLOSURE_TARGETS {
            return Err(too_many_targets());
        }
        let past = |what: &str, limit: usize| {
            Err(HtsError::TooCostly(format!(
                "closure table \"{name}\" would hold more than {limit} {what}"
            )))
        };
        if grown.concepts > MAX_CLOSURE_TABLE_CONCEPTS {
            return past("concepts", MAX_CLOSURE_TABLE_CONCEPTS);
        }
        if grown.ancestors > MAX_CLOSURE_TABLE_ANCESTORS {
            return past("concept ancestors", MAX_CLOSURE_TABLE_ANCESTORS);
        }
        if grown.entries > MAX_CLOSURE_TABLE_ENTRIES {
            return past("entries", MAX_CLOSURE_TABLE_ENTRIES);
        }
        Ok(grown)
    }
}

/// The error for an answer past [`MAX_CLOSURE_TARGETS`].
pub(crate) fn too_many_targets() -> HtsError {
    HtsError::TooCostly(format!(
        "$closure answer would hold more than {MAX_CLOSURE_TARGETS} targets; \
         send fewer related concepts per request, or resynchronise from a later version"
    ))
}

/// The error for a table past [`MAX_CLOSURE_TABLES`].
pub(crate) fn too_many_tables() -> HtsError {
    HtsError::TooCostly(format!(
        "the server keeps at most {MAX_CLOSURE_TABLES} closure tables; dispose of one first"
    ))
}

/// Collects the entries of a `$closure` answer, in any order, into its
/// groups.
#[derive(Debug, Default)]
pub(crate) struct EntryGroups {
    groups: Vec<GroupEntries>,
    by_system: HashMap<String, usize>,
    targets: usize,
}

#[derive(Debug)]
struct GroupEntries {
    system: String,
    codes: Vec<String>,
    positions: HashMap<String, u32>,
    /// (narrower, broader), as positions into `codes`.
    pairs: Vec<(u32, u32)>,
}

impl GroupEntries {
    fn position(&mut self, code: &str) -> u32 {
        if let Some(position) = self.positions.get(code) {
            return *position;
        }
        let position = self.codes.len() as u32;
        self.codes.push(code.to_string());
        self.positions.insert(code.to_string(), position);
        position
    }
}

impl EntryGroups {
    /// Adds the entry "`source` is narrower than `target`" of code system
    /// `system`.
    ///
    /// Returns [`HtsError::TooCostly`] once the answer passes
    /// [`MAX_CLOSURE_TARGETS`].
    pub(crate) fn push(
        &mut self,
        system: &str,
        source: &str,
        target: &str,
    ) -> Result<(), HtsError> {
        self.targets += 1;
        if self.targets > MAX_CLOSURE_TARGETS {
            return Err(too_many_targets());
        }
        let index = match self.by_system.get(system) {
            Some(index) => *index,
            None => {
                self.groups.push(GroupEntries {
                    system: system.to_string(),
                    codes: Vec::new(),
                    positions: HashMap::new(),
                    pairs: Vec::new(),
                });
                self.by_system
                    .insert(system.to_string(), self.groups.len() - 1);
                self.groups.len() - 1
            }
        };
        let group = &mut self.groups[index];
        let pair = (group.position(source), group.position(target));
        group.pairs.push(pair);
        Ok(())
    }

    /// The groups, sorted so that a table always reads the same way on every
    /// backend: groups by system URL, elements by code, and each element's
    /// targets by code.
    pub(crate) fn into_groups(mut self) -> Vec<ClosureGroup> {
        self.groups.sort_by(|a, b| a.system.cmp(&b.system));
        self.groups
            .into_iter()
            .map(|group| {
                // Where each code goes once the codes are sorted.
                let mut order: Vec<u32> = (0..group.codes.len() as u32).collect();
                order.sort_by(|a, b| group.codes[*a as usize].cmp(&group.codes[*b as usize]));
                let mut sorted_position = vec![0u32; order.len()];
                for (to, from) in order.iter().enumerate() {
                    sorted_position[*from as usize] = to as u32;
                }
                let mut broader = vec![Vec::new(); order.len()];
                for (narrower, above) in &group.pairs {
                    broader[sorted_position[*narrower as usize] as usize]
                        .push(sorted_position[*above as usize]);
                }
                for above in &mut broader {
                    above.sort_unstable();
                    above.dedup();
                }
                let mut codes: Vec<Option<String>> = group.codes.into_iter().map(Some).collect();
                let codes = order
                    .iter()
                    .filter_map(|from| codes[*from as usize].take())
                    .collect();
                ClosureGroup::new(group.system, codes, broader)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CLOSURE_RELATION;
    use serde_json::json;

    #[test]
    fn a_concept_on_a_cycle_is_counted_once() {
        let mut cycles = HierarchyCycles::default();
        assert_eq!(cycles.count(), 0);
        // One call per edge that leads back to the concept.
        cycles.found("x");
        cycles.found("x");
        cycles.found("y");
        assert_eq!(cycles.count(), 2);
        assert_eq!(cycles.sample, ["x", "y"]);
        // More than the log line names are still counted.
        for n in 0..50 {
            cycles.found(&format!("c{n}"));
        }
        assert_eq!(cycles.count(), 52);
        assert_eq!(cycles.sample.len(), HierarchyCycles::SAMPLE);
    }

    fn request(name: &str) -> ClosureRequest {
        ClosureRequest {
            name: name.to_string(),
            ..Default::default()
        }
    }

    fn concept(code: &str) -> CodingConcept {
        CodingConcept {
            system: "http://example.org/cs".into(),
            code: code.into(),
            display: None,
        }
    }

    #[test]
    fn a_request_with_only_a_name_initialises() {
        assert_eq!(
            ClosureCall::of(&request("t")).unwrap(),
            ClosureCall::Initialise
        );
    }

    #[test]
    fn reset_initialises_even_with_concepts() {
        let mut req = request("t");
        req.reset = true;
        req.concept = vec![concept("a")];
        req.tx_resources = vec![json!({"resourceType": "CodeSystem", "url": "http://x"})];
        assert_eq!(ClosureCall::of(&req).unwrap(), ClosureCall::Initialise);
    }

    #[test]
    fn concepts_add_and_a_version_resyncs() {
        let mut req = request("t");
        req.concept = vec![concept("a")];
        assert_eq!(ClosureCall::of(&req).unwrap(), ClosureCall::Add);
        let mut req = request("t");
        req.version = Some("3".into());
        assert_eq!(
            ClosureCall::of(&req).unwrap(),
            ClosureCall::Resync("3".into())
        );
    }

    #[test]
    fn dispose_stands_alone() {
        let mut req = request("t");
        req.dispose = true;
        assert_eq!(ClosureCall::of(&req).unwrap(), ClosureCall::Dispose);
        req.concept = vec![concept("a")];
        assert!(matches!(
            ClosureCall::of(&req),
            Err(HtsError::InvalidRequest(_))
        ));
    }

    #[test]
    fn parameters_that_do_not_go_together_are_refused() {
        let mut both = request("t");
        both.concept = vec![concept("a")];
        both.version = Some("1".into());
        let mut reset_version = request("t");
        reset_version.reset = true;
        reset_version.version = Some("1".into());
        let mut late_resource = request("t");
        late_resource.concept = vec![concept("a")];
        late_resource.tx_resources = vec![json!({"resourceType": "CodeSystem", "url": "http://x"})];
        for req in [both, reset_version, late_resource] {
            assert!(
                matches!(ClosureCall::of(&req), Err(HtsError::InvalidRequest(_))),
                "{req:?}"
            );
        }
    }

    #[test]
    fn names_with_whitespace_or_too_long_are_refused() {
        for name in [
            "",
            "a b",
            "a\tb",
            "a\u{0}b",
            &"x".repeat(MAX_CLOSURE_NAME_CHARS + 1),
        ] {
            assert!(
                matches!(
                    ClosureCall::of(&request(name)),
                    Err(HtsError::InvalidRequest(_))
                ),
                "{name:?}"
            );
        }
        ClosureCall::of(&request(&"x".repeat(MAX_CLOSURE_NAME_CHARS))).unwrap();
        ClosureCall::of(&request("55e02fcb-d7a6-46db-94b4-3c3a4b619f7c")).unwrap();
    }

    #[test]
    fn a_resync_version_is_a_whole_number_up_to_the_current_version() {
        assert_eq!(resync_version("0", "t", 6).unwrap(), 0);
        assert_eq!(resync_version(" 6 ", "t", 6).unwrap(), 6);
        for raw in ["7", "-1", "+1", "1.0", "", "two"] {
            assert!(
                matches!(
                    resync_version(raw, "t", 6),
                    Err(HtsError::InvalidRequest(_))
                ),
                "{raw:?}"
            );
        }
    }

    fn nested_code_system() -> Value {
        json!({
            "resourceType": "CodeSystem",
            "url": "http://example.org/cs",
            "content": "complete",
            "concept": [
                {"code": "root", "concept": [
                    {"code": "mid", "concept": [{"code": "leaf"}]},
                    {"code": "other"}
                ]},
                {"code": "adopted", "property": [{"code": "parent", "valueCode": "mid"}]},
                {"code": "alone"}
            ]
        })
    }

    #[test]
    fn kept_code_systems_answer_ancestors_from_nesting_and_parent_properties() {
        let kept = TxHierarchies::from_resources(&[nested_code_system()]);
        let sorted = |code: &str| {
            let mut found = kept.ancestors("http://example.org/cs", code).unwrap();
            found.sort();
            found
        };
        assert_eq!(sorted("leaf"), ["mid", "root"]);
        assert_eq!(sorted("adopted"), ["mid", "root"]);
        assert_eq!(sorted("other"), ["root"]);
        assert!(sorted("root").is_empty());
        assert!(sorted("alone").is_empty());
        assert!(sorted("unknown").is_empty());
        assert!(
            kept.ancestors("http://example.org/elsewhere", "leaf")
                .is_none()
        );
    }

    /// One concept may carry as many `parent` properties as the bytes kept
    /// with a table allow. Reading them is linear: 200,000 parents take well
    /// under a second, where searching the list for each parent added (20
    /// billion comparisons) takes minutes. A parent that is repeated counts
    /// once.
    #[test]
    fn a_concept_with_very_many_parents_is_read_in_linear_time() {
        const PARENTS: usize = 200_000;
        let mut property: Vec<Value> = (0..PARENTS)
            .map(|i| json!({"code": "parent", "valueCode": format!("p{i:06}")}))
            .collect();
        property.push(json!({"code": "parent", "valueCode": "p000000"}));
        property.push(json!({"code": "parent", "valueCode": "p199999"}));
        let resource = json!({
            "resourceType": "CodeSystem",
            "url": "http://example.org/cs",
            "concept": [
                {"code": "child", "property": property},
                {"code": "p000007", "property": [
                    {"code": "parent", "valueCode": "top"},
                    {"code": "parent", "valueCode": "top"}
                ]}
            ]
        });

        let started = std::time::Instant::now();
        let kept = TxHierarchies::from_resources(&[resource]);
        let mut found = kept.ancestors("http://example.org/cs", "child").unwrap();
        let elapsed = started.elapsed();

        found.sort();
        assert_eq!(found.len(), PARENTS + 1, "each parent once, and `top`");
        assert_eq!(found[0], "p000000");
        assert_eq!(found[PARENTS - 1], "p199999");
        assert_eq!(found[PARENTS], "top");
        assert_eq!(
            kept.ancestors("http://example.org/cs", "p000007").unwrap(),
            ["top"]
        );
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "reading {PARENTS} parents took {elapsed:?}"
        );
    }

    #[test]
    fn a_code_in_a_cycle_is_not_its_own_ancestor() {
        let kept = TxHierarchies::from_resources(&[json!({
            "resourceType": "CodeSystem",
            "url": "http://example.org/cs",
            "concept": [
                {"code": "a", "property": [{"code": "parent", "valueCode": "b"}]},
                {"code": "b", "property": [{"code": "parent", "valueCode": "a"}]}
            ]
        })]);
        assert_eq!(kept.ancestors("http://example.org/cs", "a").unwrap(), ["b"]);
        assert_eq!(kept.ancestors("http://example.org/cs", "b").unwrap(), ["a"]);
    }

    #[test]
    fn only_code_systems_are_kept_and_they_round_trip() {
        let resources = [
            json!({"resourceType": "ValueSet", "url": "http://example.org/vs"}),
            json!({"resourceType": "CodeSystem"}),
            nested_code_system(),
        ];
        let stored = stored_resources(&resources).unwrap();
        assert_eq!(stored.len(), 1);
        let kept = TxHierarchies::from_stored(&stored);
        assert_eq!(
            kept.ancestors("http://example.org/cs", "other").unwrap(),
            ["root"]
        );
    }

    #[test]
    fn kept_code_systems_past_the_byte_limit_are_too_costly() {
        let big = json!({
            "resourceType": "CodeSystem",
            "url": "http://example.org/cs",
            "description": "x".repeat(MAX_CLOSURE_RESOURCE_BYTES)
        });
        assert!(matches!(
            stored_resources(&[big]),
            Err(HtsError::TooCostly(_))
        ));
    }

    #[test]
    fn distinct_concepts_keep_their_first_position() {
        let concepts = ["b", "a", "b", "c", "a"].map(concept);
        let codes: Vec<&str> = distinct_concepts(&concepts).iter().map(|c| c.1).collect();
        assert_eq!(codes, ["b", "a", "c"]);
    }

    #[test]
    fn entries_are_grouped_and_sorted_whatever_order_they_come_in() {
        let mut entries = EntryGroups::default();
        for (system, source, target) in [
            ("http://example.org/z", "leaf", "root"),
            ("http://example.org/a", "mid", "root"),
            ("http://example.org/a", "leaf", "root"),
            ("http://example.org/a", "leaf", "mid"),
            ("http://example.org/a", "leaf", "mid"),
        ] {
            entries.push(system, source, target).unwrap();
        }
        let groups = entries.into_groups();
        let relation = |code: &str| json!({"code": code, CLOSURE_RELATION.0: CLOSURE_RELATION.1});
        assert_eq!(
            serde_json::to_value(&groups).unwrap(),
            json!([
                {
                    "source": "http://example.org/a",
                    "target": "http://example.org/a",
                    "element": [
                        {"code": "leaf", "target": [relation("mid"), relation("root")]},
                        {"code": "mid", "target": [relation("root")]}
                    ]
                },
                {
                    "source": "http://example.org/z",
                    "target": "http://example.org/z",
                    "element": [{"code": "leaf", "target": [relation("root")]}]
                }
            ])
        );
        assert_eq!(groups[0].target_count(), 3);
    }

    #[test]
    fn an_answer_past_the_target_limit_is_too_costly() {
        let mut entries = EntryGroups::default();
        for i in 0..MAX_CLOSURE_TARGETS {
            entries.push("s", &format!("c{i}"), "root").unwrap();
        }
        let err = entries.push("s", "one-more", "root").unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
    }

    #[test]
    fn the_ancestor_budget_refuses_past_its_limit() {
        let mut budget = AncestorBudget::default();
        budget.charge(MAX_CLOSURE_REQUEST_ANCESTORS).unwrap();
        budget.charge(0).unwrap();
        let err = budget.charge(1).unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
    }

    fn empty_table() -> TableState {
        TableState {
            id: 1,
            version: 4,
            concepts: 0,
            ancestors: 0,
            entries: 0,
        }
    }

    #[test]
    fn an_add_moves_the_table_one_version_on() {
        let grown = empty_table().after_add("t", 2, 5, 3).unwrap();
        assert_eq!(
            grown,
            TableState {
                id: 1,
                version: 5,
                concepts: 2,
                ancestors: 5,
                entries: 3
            }
        );
    }

    #[test]
    fn an_add_past_a_table_limit_is_too_costly() {
        let table = empty_table();
        table
            .after_add("t", MAX_CLOSURE_TABLE_CONCEPTS, 0, 0)
            .unwrap();
        for (concepts, ancestors, entries) in [
            (MAX_CLOSURE_TABLE_CONCEPTS + 1, 0, 0),
            (1, MAX_CLOSURE_TABLE_ANCESTORS + 1, 0),
            (1, 0, MAX_CLOSURE_TARGETS + 1),
        ] {
            let err = table
                .after_add("t", concepts, ancestors, entries)
                .unwrap_err();
            assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
        }
        let full = TableState {
            entries: MAX_CLOSURE_TABLE_ENTRIES,
            ..table
        };
        let err = full.after_add("t", 1, 0, 1).unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
    }
}
