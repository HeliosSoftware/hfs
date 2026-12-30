//! Backend-agnostic FHIR Bundle parser.
//!
//! [`parse_bundle`] deserialises a raw FHIR Bundle JSON payload into a
//! [`ParsedBundle`] intermediate representation.  Both the SQLite and
//! PostgreSQL write layers consume this representation, so all JSON-walking
//! logic lives here exactly once.
//!
//! ## What this module does NOT do
//!
//! It does not touch any database.  All DB writes happen in the backend-specific
//! modules (`import/fhir_bundle.rs` for SQLite,
//! `backend/postgres/mod.rs` for PostgreSQL).

use serde_json::Value;
use uuid::Uuid;

use crate::error::HtsError;
use crate::import::hierarchy_edges::{CodeSpellings, EdgeKind, HierarchyProperties};

// ── Public intermediate types ─────────────────────────────────────────────────

/// A FHIR Bundle parsed into backend-agnostic Rust structs.
///
/// Resources are partitioned in import-dependency order:
/// CodeSystems first, then ValueSets, then ConceptMaps.
///
/// `parse_errors` accumulates non-fatal parse failures (e.g. a CodeSystem
/// missing its `url`).  Write layers should propagate these into
/// [`super::ImportStats::errors`] so callers can return HTTP 207 Multi-Status.
#[derive(Debug, Default)]
pub struct ParsedBundle {
    pub code_systems: Vec<ParsedCodeSystem>,
    pub value_sets: Vec<ParsedValueSet>,
    pub concept_maps: Vec<ParsedConceptMap>,
    /// Non-fatal parse errors.  Resources with errors are skipped; the rest
    /// of the bundle continues to be imported.
    pub parse_errors: Vec<String>,
    /// Optimization hint: when `true`, every code system in this bundle is
    /// known to have had **no concepts** in the database before this import
    /// session began, so the per-concept delete-before-reinsert of
    /// properties/designations is pointless and can be skipped. Set by the
    /// chunked filesystem importers (SNOMED RF2, LOINC) after a single
    /// pre-import probe; it stays `true` across every batch of a fresh load.
    /// Defaults to `false` (always replace), which is always correct — the flag
    /// is purely a fast-path for first-time bulk loads. Importers MUST leave it
    /// `false` whenever the target may already contain concepts (re-import).
    pub fresh_load: bool,
    /// When `true`, the write layer does not rebuild `concept_closure` for code
    /// systems that already held concepts before this bundle. Rebuilding after
    /// every batch of a chunked bulk load (SNOMED RF2, LOINC, RxNorm, …) is
    /// O(n²), so those importers set this on each batch and leave the single
    /// rebuild to `finalize_after_bootstrap` / `migrate_concept_closure*`.
    /// Systems that were empty before the bundle are still rebuilt (cheap).
    ///
    /// Defaults to `false`: every code system the bundle writes gets its
    /// closure rebuilt before the import returns, so a plain re-import never
    /// leaves `$subsumes` / `is-a` answering from a wiped closure (#2128).
    pub defer_closure: bool,
}

/// Authority rank for a resource we have POSITIVE evidence is authoritative:
/// the package that shipped it declares a `canonical` base that covers the
/// resource's URL, or it came from a native importer loading a publisher's own
/// distribution (SNOMED RF2, LOINC, RxNorm, …). Lower wins.
pub const AUTHORITY_OWNER: i32 = 0;

/// Authority rank for a resource whose provenance we cannot vouch for.
///
/// This is the DEFAULT, and the distinction from [`AUTHORITY_OWNER`] is the
/// whole point: we only ever *promote* on positive evidence, never *demote* on
/// the absence of it. A row is `UNKNOWN` when it arrived outside any package
/// (REST write, `$import-bundle`, CLI bundle) or when the package that shipped
/// it does not declare a canonical base covering the URL.
///
/// That second case deliberately conflates two situations we cannot tell apart:
///
/// * `hl7.fhir.r4.core` re-publishing `http://terminology.hl7.org/...` — a
///   genuine stale copy, which must lose to THO's original. This is issue #200.
/// * `us.nlm.vsac` shipping `http://cts.nlm.nih.gov/...` while declaring the
///   fhir.org *registry* base `http://fhir.org/packages/us.nlm.vsac` — a genuine
///   ORIGINAL whose manifest simply doesn't describe its content's authority.
///   14,850 of its ValueSets look identical to a "copy" under this rule.
///
/// Conflating them is safe precisely because rank is only ever a TIEBREAK among
/// rows sharing one canonical URL. Being `UNKNOWN` costs a row nothing unless a
/// demonstrable owner of the same URL exists — VSAC's rows have no rival, so they
/// still win their URLs outright. An earlier draft ranked these as a definite
/// "foreign copy" (2) and treated non-package writes as owners (0); that was
/// wrong twice over. It asserted a fact about VSAC we had not established, and —
/// because `vs_precedence_order_by` has no content/has-concepts tier to absorb
/// the error — it let any REST upload outrank the real VSAC definition outright.
pub const AUTHORITY_UNKNOWN: i32 = 1;

/// Sentinel meaning "no source has claimed this row yet", used by the import
/// upsert's `MIN(COALESCE(authority_rank, …), ?)` / `LEAST(...)` so that a row
/// which predates the column (NULL) is overwritten by the first source to claim
/// it, rather than reading as an authoritative 0 and pinning a stale copy.
///
/// It must stay strictly greater than every real rank. Note the deliberate
/// asymmetry: on WRITE, NULL is the *weakest* value (this sentinel); on a
/// CodeSystem or ValueSet READ it coalesces to 0, the *strongest*, so that a
/// database which has not yet re-imported behaves exactly as it did before the
/// column existed. ConceptMaps are read differently: [`claims_id`] and
/// `$translate` without a `url` read a NULL rank as [`AUTHORITY_UNKNOWN`].
pub const AUTHORITY_UNCLAIMED: i32 = 9;

/// Classify a resource against the canonical base declared by the package that
/// shipped it (`package.json` → `canonical`).
///
/// Returns [`AUTHORITY_OWNER`] only on positive evidence — the package declares a
/// canonical base and the resource's URL sits under it. Everything else, including
/// a resource that arrived with no package context at all, is [`AUTHORITY_UNKNOWN`].
///
/// The asymmetry is deliberate and load-bearing. Defaulting an unattributed write
/// to OWNER would mean an operator (or, on a server without auth, anyone) replaying
/// `hl7.fhir.r4.core`'s truncated copy through `$import-bundle` would stamp it rank
/// 0 — and since the upsert's `MIN` only ever lowers a rank, that copy would
/// outrank THO's original permanently and reinstate issue #200 with no way back.
pub fn authority_rank_for(url: &str, package_canonical: Option<&str>) -> i32 {
    match package_canonical {
        Some(base) if !base.is_empty() && url_is_under(url, base) => AUTHORITY_OWNER,
        _ => AUTHORITY_UNKNOWN,
    }
}

/// Refuse to let a weaker-ranked source replace the content of a stored
/// `(url, version)` row. The import upsert keeps the strongest rank ever
/// asserted for a row, so without this check an unattributed import could
/// put its own content on a row that stays authoritative.
pub fn check_authority(
    kind: &str,
    url: &str,
    version: Option<&str>,
    existing_rank: i32,
    incoming_rank: i32,
) -> Result<(), HtsError> {
    if existing_rank < incoming_rank {
        return Err(HtsError::Conflict(format!(
            "{kind} {url}|{} is owned by an authoritative source; an unattributed import cannot replace it",
            version.unwrap_or("")
        )));
    }
    Ok(())
}

/// Whether an import of `incoming_rank` may take a ConceptMap id away from the
/// stored map that holds it (or move the map it is replacing onto its own id).
///
/// Only a strictly stronger source does: between equal ranks the first holder
/// keeps the id, so ids stay stable across re-imports. An unranked holder
/// counts as [`AUTHORITY_UNKNOWN`] here, not as unclaimed, so an unattributed
/// import cannot move a map stored before the column existed.
pub fn claims_id(incoming_rank: i32, holder_rank: Option<i32>) -> bool {
    incoming_rank < holder_rank.unwrap_or(AUTHORITY_UNKNOWN)
}

/// `true` when `url` sits under the canonical `base`, respecting path
/// boundaries: `http://hl7.org/fhir` owns `http://hl7.org/fhir/CodeSystem/x`
/// but NOT `http://hl7.org/fhirpath/x`. A bare `starts_with` would claim the
/// latter and wrongly mark a genuine original as unattributed.
fn url_is_under(url: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    match url.strip_prefix(base) {
        Some("") => true,
        Some(rest) => rest.starts_with('/'),
        None => false,
    }
}

/// A single FHIR CodeSystem resource extracted from a Bundle entry.
#[derive(Debug)]
pub struct ParsedCodeSystem {
    pub id: String,
    pub url: String,
    pub version: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub status: String,
    pub content: String,
    /// Flat list of all concepts in the system (including nested descendants).
    /// Each entry carries `parent_code` so the hierarchy can be reconstructed.
    pub concepts: Vec<ParsedConcept>,
    /// The properties under which this code system states its hierarchy.
    pub hierarchy_properties: HierarchyProperties,
    /// The full original JSON resource (stored in `resource_json` column).
    pub resource_json: Value,
    /// Provenance precedence among rows sharing this canonical URL.
    /// See [`authority_rank_for`].
    pub authority_rank: i32,
}

/// One concept row, already flattened from the potentially nested FHIR tree.
///
/// The concept's hierarchy edges are [`ParsedConcept::edges`]: its nesting
/// parent and what its `parent` / `child` properties state.
#[derive(Debug)]
pub struct ParsedConcept {
    pub code: String,
    pub display: Option<String>,
    pub definition: Option<String>,
    pub properties: Vec<ParsedProperty>,
    pub designations: Vec<ParsedDesignation>,
    /// The concept this one is nested in, if any (or, from a native importer,
    /// its first parent). One of the edges [`ParsedConcept::edges`] yields.
    pub parent_code: Option<String>,
}

impl ParsedConcept {
    /// Every hierarchy edge this concept states, as `(parent, child)` codes:
    /// the concept it is nested in, each `parent` property value above it and
    /// each `child` property value below it. An edge can come up more than
    /// once; an edge from a concept to itself is left out.
    ///
    /// This is the only reading of a concept's edges: the writers of both
    /// backends and `$closure` take them from here.
    pub fn edges(&self) -> impl Iterator<Item = (&str, &str)> {
        let code = self.code.as_str();
        let nested = self.parent_code.as_deref().map(|parent| (parent, code));
        let stated = self.properties.iter().filter_map(move |property| {
            let (kind, other) = property.edge_target()?;
            Some(match kind {
                EdgeKind::Parent => (other, code),
                EdgeKind::Child => (code, other),
            })
        });
        nested
            .into_iter()
            .chain(stated)
            .filter(|(parent, child)| parent != child)
    }
}

/// A single FHIR concept property (e.g. `inactive`, `parent`).
#[derive(Debug)]
pub struct ParsedProperty {
    pub code: String,
    pub value_type: String,
    pub value: String,
    /// What the property states about the hierarchy, if anything: its value
    /// is a parent or a child of the concept. See [`HierarchyProperties`].
    pub edge: Option<EdgeKind>,
    /// The stored spelling of the code the value names, when the code system
    /// is not case sensitive and writes that code in another case than the
    /// value does. `None` when the value is the code as stored.
    pub edge_code: Option<String>,
}

impl ParsedProperty {
    /// The edge this property states: its direction and the code at the
    /// other end.
    pub fn edge_target(&self) -> Option<(EdgeKind, &str)> {
        let kind = self.edge?;
        Some((kind, self.edge_code.as_deref().unwrap_or(&self.value)))
    }
}

/// A single FHIR concept designation (alternate name or translation).
#[derive(Debug)]
pub struct ParsedDesignation {
    pub language: Option<String>,
    pub use_system: Option<String>,
    pub use_code: Option<String>,
    pub value: String,
}

/// A single FHIR ValueSet resource extracted from a Bundle entry.
#[derive(Debug)]
pub struct ParsedValueSet {
    pub id: String,
    pub url: String,
    pub version: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub status: String,
    /// The `compose` element serialised back to JSON, stored verbatim for
    /// lazy expansion.  `None` when the ValueSet has no `compose`.
    pub compose_json: Option<String>,
    pub resource_json: Value,
    /// Provenance precedence among rows sharing this canonical URL.
    /// See [`authority_rank_for`].
    pub authority_rank: i32,
}

/// A single FHIR ConceptMap resource extracted from a Bundle entry.
#[derive(Debug)]
pub struct ParsedConceptMap {
    pub id: String,
    pub url: String,
    pub version: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub source_uri: Option<String>,
    pub target_uri: Option<String>,
    pub status: String,
    /// The groups of the map: which code systems it maps between, and what
    /// each does with a code it has no element for.
    pub groups: Vec<ParsedMapGroup>,
    /// Flat list of all source→target mappings across all groups.
    pub elements: Vec<ParsedMapElement>,
    pub resource_json: Value,
    /// Provenance precedence of the source, as for CodeSystems and ValueSets.
    /// See [`authority_rank_for`].
    pub authority_rank: i32,
}

/// One row in `concept_map_groups`: a `ConceptMap.group`, without its
/// elements. Groups that share source and target system are one row.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedMapGroup {
    /// `group.source` without a `|version`.
    pub source_system: String,
    /// `group.target` without a `|version`.
    pub target_system: String,
    /// The version `group.source` names (R4 `sourceVersion`), if any.
    pub source_version: Option<String>,
    /// The version `group.target` names (R4 `targetVersion`), if any.
    pub target_version: Option<String>,
    /// `group.unmapped` as JSON text in the form
    /// [`crate::translate_engine::Unmapped`] reads: `mode` (`fixed`,
    /// `use-source-code`, `other-map`), `code`, `display`, `relationship`,
    /// `valueSet`, `otherMap`. R4's `provided` and `url` are stored under the
    /// R5 names.
    pub unmapped: Option<String>,
}

/// One row in `concept_map_elements`.
#[derive(Debug)]
pub struct ParsedMapElement {
    pub source_system: String,
    /// Empty when the element names a value set instead of a code
    /// (`extra.sourceValueSet`).
    pub source_code: String,
    pub target_system: String,
    /// Empty when the element states that the code has no mapping
    /// (`extra.noMap`) or the target names a value set
    /// (`extra.targetValueSet`).
    pub target_code: String,
    /// The target's `relationship` (R5) or `equivalence` (R4), as written.
    pub equivalence: String,
    /// What else `$translate` reports or needs, as JSON text in the form
    /// [`crate::translate_engine::ElementExtra`] reads; `None` for a plain
    /// code to code mapping.
    pub extra: Option<String>,
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Parse a raw FHIR Bundle JSON payload into a [`ParsedBundle`].
///
/// Validates that the root `resourceType` is `"Bundle"`.  Partitions entries
/// into CodeSystems, ValueSets, and ConceptMaps (in that order, to match
/// import-dependency order).  Unknown resource types are logged at `debug`
/// level and skipped.
///
/// # Errors
///
/// Returns [`HtsError::InvalidRequest`] when the bytes are not valid JSON or
/// the root resource is not a Bundle.
pub fn parse_bundle(data: &[u8]) -> Result<ParsedBundle, HtsError> {
    // No package context: REST writes, `$import-bundle`, and CLI bundles are
    // treated as authoritative for whatever canonical they declare.
    parse_bundle_from_package(data, None)
}

/// Parse a Bundle that arrived inside a FHIR NPM package, whose `package.json`
/// declared `package_canonical` as the canonical base it owns.
///
/// Provenance is an explicit parameter, NOT a field on the payload. An earlier
/// draft smuggled it through a non-FHIR `_htsSourceCanonical` key on the Bundle
/// wrapper, which meant an untrusted `POST /import` body could set the value
/// that decides which definition of a canonical URL is authoritative. Trust
/// input must come from the caller, never from the bytes being parsed.
pub fn parse_bundle_from_package(
    data: &[u8],
    package_canonical: Option<&str>,
) -> Result<ParsedBundle, HtsError> {
    let root: Value = serde_json::from_slice(data)
        .map_err(|e| HtsError::InvalidRequest(format!("Invalid JSON: {e}")))?;

    let resource_type = root["resourceType"].as_str().unwrap_or("");
    if resource_type != "Bundle" {
        return Err(HtsError::InvalidRequest(format!(
            "Expected a FHIR Bundle resource, got '{resource_type}'"
        )));
    }

    let mut bundle = ParsedBundle::default();

    let entries = root["entry"].as_array().cloned().unwrap_or_default();
    for entry in &entries {
        let resource = &entry["resource"];
        if resource.is_null() {
            continue;
        }
        let rid = resource["id"].as_str().unwrap_or("<no-id>");
        if let Some(rt @ ("CodeSystem" | "ValueSet" | "ConceptMap")) =
            resource["resourceType"].as_str()
            && let Some(key) = first_invalid_element_name(resource)
        {
            let shown: String = key.chars().take(MAX_REPORTED_KEY_CHARS).collect();
            bundle.parse_errors.push(format!(
                "{rt} '{rid}' skipped: key {shown:?} is not a valid FHIR element name"
            ));
            continue;
        }
        match resource["resourceType"].as_str() {
            Some("CodeSystem") => match parse_code_system(resource) {
                Some(mut cs) => {
                    cs.authority_rank = authority_rank_for(&cs.url, package_canonical);
                    bundle.code_systems.push(cs);
                }
                None => bundle.parse_errors.push(format!(
                    "CodeSystem '{rid}' skipped: missing required field 'url'"
                )),
            },
            Some("ValueSet") => match parse_value_set(resource) {
                Some(mut vs) => {
                    vs.authority_rank = authority_rank_for(&vs.url, package_canonical);
                    bundle.value_sets.push(vs);
                }
                None => bundle.parse_errors.push(format!(
                    "ValueSet '{rid}' skipped: missing required field 'url'"
                )),
            },
            Some("ConceptMap") => match parse_concept_map(resource) {
                Some(mut cm) => {
                    cm.authority_rank = authority_rank_for(&cm.url, package_canonical);
                    bundle.concept_maps.push(cm);
                }
                None => bundle.parse_errors.push(format!(
                    "ConceptMap '{rid}' skipped: missing required field 'url'"
                )),
            },
            Some(rt) => {
                tracing::debug!(
                    resource_type = rt,
                    "Skipping unsupported resource type in Bundle"
                );
            }
            None => {}
        }
    }

    Ok(bundle)
}

/// How many characters of an offending key an error message quotes.
const MAX_REPORTED_KEY_CHARS: usize = 64;

/// The first object key anywhere inside `value` that cannot be a FHIR element
/// name, by the rule the XML rendering applies
/// ([`crate::operations::format::is_xml_element_name`]). A resource that
/// passes has the same elements in its JSON and XML forms.
pub(crate) fn first_invalid_element_name(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => map.iter().find_map(|(key, child)| {
            if crate::operations::format::is_xml_element_name(key) {
                first_invalid_element_name(child)
            } else {
                Some(key.as_str())
            }
        }),
        Value::Array(items) => items.iter().find_map(first_invalid_element_name),
        _ => None,
    }
}

// ── CodeSystem parsing ────────────────────────────────────────────────────────

/// Parse a single CodeSystem JSON value (e.g. from a CRUD handler).
///
/// Returns `None` when `url` is absent.
pub fn parse_code_system_value(cs: &Value) -> Option<ParsedCodeSystem> {
    parse_code_system(cs)
}

/// Parse a single ValueSet JSON value.
pub fn parse_value_set_value(vs: &Value) -> Option<ParsedValueSet> {
    parse_value_set(vs)
}

/// Parse a single ConceptMap JSON value.
pub fn parse_concept_map_value(cm: &Value) -> Option<ParsedConceptMap> {
    parse_concept_map(cm)
}

fn parse_code_system(cs: &Value) -> Option<ParsedCodeSystem> {
    let url = cs["url"].as_str()?;

    let id = cs["id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let (concepts, hierarchy_properties) = parse_code_system_concepts(cs);

    Some(ParsedCodeSystem {
        id,
        url: url.to_owned(),
        version: cs["version"].as_str().map(str::to_owned),
        name: cs["name"].as_str().map(str::to_owned),
        title: cs["title"].as_str().map(str::to_owned),
        status: cs["status"].as_str().unwrap_or("active").to_owned(),
        content: cs["content"].as_str().unwrap_or("complete").to_owned(),
        concepts,
        hierarchy_properties,
        resource_json: cs.clone(),
        authority_rank: AUTHORITY_UNKNOWN,
    })
}

/// The concepts of the CodeSystem `cs`, flattened, with their hierarchy edges
/// marked, and the properties under which it states its hierarchy.
///
/// This is the reading of a CodeSystem's concepts that the import stores. A
/// code system that is used without being stored (one a request supplies as
/// `tx-resource`) is read with it too, so that the two cannot differ in what
/// a concept, a property or an edge is.
pub(crate) fn parse_code_system_concepts(cs: &Value) -> (Vec<ParsedConcept>, HierarchyProperties) {
    let mut concepts: Vec<ParsedConcept> = Vec::new();
    let hierarchy_properties = HierarchyProperties::of(cs);

    if let Some(top_level) = cs["concept"].as_array() {
        flatten_concepts(top_level, None, &hierarchy_properties, &mut concepts);
    }
    respell_edge_codes(&mut concepts, cs["caseSensitive"].as_bool());
    (concepts, hierarchy_properties)
}

/// Recursively flatten a nested concept tree into a flat `Vec<ParsedConcept>`.
///
/// `parent_code` is the concept a concept is nested in. The properties that
/// state a hierarchy edge are marked as such (see [`ParsedConcept::edges`]).
fn flatten_concepts(
    concepts: &[Value],
    nesting_parent: Option<&str>,
    hierarchy_properties: &HierarchyProperties,
    out: &mut Vec<ParsedConcept>,
) {
    for concept_val in concepts {
        let code = match concept_val["code"].as_str() {
            Some(c) => c.to_owned(),
            None => continue, // skip malformed
        };

        let display = concept_val["display"].as_str().map(str::to_owned);
        let definition = concept_val["definition"].as_str().map(str::to_owned);

        let mut properties: Vec<ParsedProperty> = Vec::new();

        if let Some(props) = concept_val["property"].as_array() {
            for prop in props {
                if let Some(p) = parse_property(prop, hierarchy_properties) {
                    properties.push(p);
                }
            }
        }

        // Parse designations.
        let mut designations: Vec<ParsedDesignation> = Vec::new();
        if let Some(desigs) = concept_val["designation"].as_array() {
            for desig in desigs {
                if let Some(d) = parse_designation(desig) {
                    designations.push(d);
                }
            }
        }

        let parent_code = nesting_parent.map(str::to_owned);

        out.push(ParsedConcept {
            code: code.clone(),
            display,
            definition,
            properties,
            designations,
            parent_code,
        });

        // Recurse into nested children.
        if let Some(children) = concept_val["concept"].as_array() {
            flatten_concepts(children, Some(&code), hierarchy_properties, out);
        }
    }
}

fn parse_property(
    prop: &Value,
    hierarchy_properties: &HierarchyProperties,
) -> Option<ParsedProperty> {
    let code = prop["code"].as_str()?.to_owned();
    let (value_type, value) = extract_property_value(prop);
    if value.is_empty() {
        return None;
    }

    let edge = hierarchy_properties.kind(&code, &value_type);

    Some(ParsedProperty {
        code,
        value_type,
        value,
        edge,
        edge_code: None,
    })
}

/// Point each hierarchy property at the stored spelling of the code its
/// value names, in a code system that is not case sensitive (see
/// [`CodeSpellings`]). A value that is a code of the resource as written, or
/// that names none of its codes, is left alone: its concept may be stored
/// already, or arrive with a later part of a chunked load.
fn respell_edge_codes(concepts: &mut [ParsedConcept], case_sensitive: Option<bool>) {
    if case_sensitive == Some(true)
        || !concepts
            .iter()
            .any(|c| c.properties.iter().any(|p| p.edge.is_some()))
    {
        return;
    }
    let respelled: Vec<(usize, usize, String)> = {
        let spellings =
            CodeSpellings::new(concepts.iter().map(|c| c.code.as_str()), case_sensitive);
        concepts
            .iter()
            .enumerate()
            .flat_map(|(c, concept)| {
                let spellings = &spellings;
                concept
                    .properties
                    .iter()
                    .enumerate()
                    .filter(|(_, property)| property.edge.is_some())
                    .filter_map(move |(p, property)| {
                        Some((c, p, spellings.respelled(&property.value)?.to_owned()))
                    })
            })
            .collect()
    };
    for (c, p, code) in respelled {
        concepts[c].properties[p].edge_code = Some(code);
    }
}

fn parse_designation(desig: &Value) -> Option<ParsedDesignation> {
    let value = desig["value"].as_str()?.to_owned();
    Some(ParsedDesignation {
        language: desig["language"].as_str().map(str::to_owned),
        use_system: desig["use"]["system"].as_str().map(str::to_owned),
        use_code: desig["use"]["code"].as_str().map(str::to_owned),
        value,
    })
}

/// Detect the FHIR property value type from the `valueXxx` fields present
/// in the JSON object and return `(value_type, serialised_value)`.
///
/// Returns `("string", "")` when no recognised value field is found.
pub fn extract_property_value(prop: &Value) -> (String, String) {
    if let Some(v) = prop["valueCode"].as_str() {
        return ("code".into(), v.into());
    }
    if let Some(v) = prop["valueBoolean"].as_bool() {
        return ("boolean".into(), v.to_string());
    }
    if let Some(v) = prop["valueInteger"].as_i64() {
        return ("integer".into(), v.to_string());
    }
    if let Some(v) = prop["valueDecimal"].as_f64() {
        return ("decimal".into(), v.to_string());
    }
    if let Some(v) = prop["valueString"].as_str() {
        return ("string".into(), v.into());
    }
    if let Some(v) = prop["valueDateTime"].as_str() {
        return ("dateTime".into(), v.into());
    }
    if let Some(v) = prop["value"].as_str() {
        return ("string".into(), v.into());
    }
    if prop["valueCoding"].is_object() {
        return ("Coding".into(), prop["valueCoding"].to_string());
    }
    ("string".into(), String::new())
}

// ── ValueSet parsing ──────────────────────────────────────────────────────────

fn parse_value_set(vs: &Value) -> Option<ParsedValueSet> {
    let url = vs["url"].as_str()?;

    let id = vs["id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let compose_json = vs["compose"]
        .as_object()
        .map(|_| serde_json::to_string(&vs["compose"]).unwrap_or_default());

    Some(ParsedValueSet {
        id,
        url: url.to_owned(),
        version: vs["version"].as_str().map(str::to_owned),
        name: vs["name"].as_str().map(str::to_owned),
        title: vs["title"].as_str().map(str::to_owned),
        status: vs["status"].as_str().unwrap_or("active").to_owned(),
        compose_json,
        resource_json: vs.clone(),
        authority_rank: AUTHORITY_UNKNOWN,
    })
}

// ── ConceptMap parsing ────────────────────────────────────────────────────────

/// The R6 element that R5 maps carry as an extension: a comment on the source
/// concept of an element.
const ELEMENT_COMMENT_EXTENSION: &str =
    "http://hl7.org/fhir/6.0/StructureDefinition/extension-ConceptMap.group.element.comment";

/// Splits `system|version` into its parts.
fn split_canonical(canonical: &str) -> (String, Option<String>) {
    match canonical.split_once('|') {
        Some((url, version)) if !version.is_empty() => (url.to_owned(), Some(version.to_owned())),
        Some((url, _)) => (url.to_owned(), None),
        None => (canonical.to_owned(), None),
    }
}

/// The first of `keys` that `value` has as a non-empty string.
fn first_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value[*key].as_str())
        .filter(|text| !text.is_empty())
}

/// `group.unmapped` in the stored form: R5 names whatever the map is written
/// in. `None` when the group has none or its mode is missing.
fn normalise_unmapped(unmapped: &Value) -> Option<String> {
    let mode = match unmapped["mode"].as_str()? {
        // R4 calls it `provided`.
        "provided" | "use-source-code" => "use-source-code",
        other => other,
    };
    let mut stored = serde_json::Map::new();
    stored.insert("mode".into(), Value::String(mode.to_owned()));
    for (key, sources) in [
        ("code", &["code"][..]),
        ("display", &["display"][..]),
        ("relationship", &["relationship", "equivalence"][..]),
        ("valueSet", &["valueSet"][..]),
        ("otherMap", &["otherMap", "url"][..]),
    ] {
        if let Some(text) = first_str(unmapped, sources) {
            stored.insert(key.into(), Value::String(text.to_owned()));
        }
    }
    Some(Value::Object(stored).to_string())
}

/// The comment on the source concept of an element: `comment` (R6), or the
/// extension R5 maps carry it in.
fn element_comment(element: &Value) -> Option<&str> {
    first_str(element, &["comment"]).or_else(|| {
        element["extension"].as_array()?.iter().find_map(|ext| {
            (ext["url"].as_str() == Some(ELEMENT_COMMENT_EXTENSION))
                .then(|| ext["valueString"].as_str())
                .flatten()
        })
    })
}

/// `target.dependsOn` / `target.product` in the stored form: each entry an
/// object with `attribute` (a URI where the map gives one) and the value
/// under its `value[x]` name.
///
/// R5 writes `attribute` (a code `ConceptMap.additionalAttribute` defines,
/// with its URI) and `value[x]`; R4 writes `property`, `system`, `value` and
/// `display`, where a value with a system is a Coding and one without a
/// string.
fn normalise_attributes(list: &Value, cm: &Value) -> Vec<Value> {
    let Some(entries) = list.as_array() else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let mut stored = serde_json::Map::new();
            if let Some(code) = entry["attribute"].as_str() {
                let uri = cm["additionalAttribute"]
                    .as_array()
                    .and_then(|defined| {
                        defined
                            .iter()
                            .find(|attribute| attribute["code"].as_str() == Some(code))
                    })
                    .and_then(|attribute| attribute["uri"].as_str());
                stored.insert(
                    "attribute".into(),
                    Value::String(uri.unwrap_or(code).into()),
                );
            } else if let Some(property) = entry["property"].as_str() {
                stored.insert("attribute".into(), Value::String(property.into()));
            }
            let typed = entry.as_object()?.iter().find(|(key, _)| {
                key.strip_prefix("value")
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(char::is_uppercase)
                    && key.as_str() != "valueSet"
            });
            if let Some((key, value)) = typed {
                stored.insert(key.clone(), value.clone());
            } else if let Some(value) = entry["value"].as_str() {
                match entry["system"].as_str() {
                    Some(system) => {
                        let mut coding = serde_json::Map::new();
                        coding.insert("system".into(), Value::String(system.into()));
                        coding.insert("code".into(), Value::String(value.into()));
                        if let Some(display) = entry["display"].as_str() {
                            coding.insert("display".into(), Value::String(display.into()));
                        }
                        stored.insert("valueCoding".into(), Value::Object(coding));
                    }
                    None => {
                        stored.insert("valueString".into(), Value::String(value.into()));
                    }
                }
            }
            (!stored.is_empty()).then_some(Value::Object(stored))
        })
        .collect()
}

fn parse_concept_map(cm: &Value) -> Option<ParsedConceptMap> {
    let url = cm["url"].as_str()?;

    let id = cm["id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    // The value set the map is about on each side: `sourceScope[x]` in R5,
    // `source[x]` in R4.
    let source_uri = first_str(
        cm,
        &[
            "sourceScopeUri",
            "sourceScopeCanonical",
            "sourceUri",
            "sourceCanonical",
            "sourceScope",
        ],
    )
    .map(str::to_owned);

    let target_uri = first_str(
        cm,
        &[
            "targetScopeUri",
            "targetScopeCanonical",
            "targetUri",
            "targetCanonical",
            "targetScope",
        ],
    )
    .map(str::to_owned);

    let mut parsed_groups: Vec<ParsedMapGroup> = Vec::new();
    let mut elements: Vec<ParsedMapElement> = Vec::new();
    let empty = vec![];
    let groups = cm["group"].as_array().unwrap_or(&empty);

    // Two groups are one only when they agree in both systems and both
    // versions: a map may hold a group per version of a code system (#4262).

    for group in groups {
        let (source_system, source_in_canonical) =
            split_canonical(group["source"].as_str().unwrap_or(""));
        let (target_system, target_in_canonical) =
            split_canonical(group["target"].as_str().unwrap_or(""));
        let source_version =
            source_in_canonical.or_else(|| first_str(group, &["sourceVersion"]).map(str::to_owned));
        let target_version =
            target_in_canonical.or_else(|| first_str(group, &["targetVersion"]).map(str::to_owned));
        let unmapped = normalise_unmapped(&group["unmapped"]);
        match parsed_groups.iter_mut().find(|g| {
            g.source_system == source_system
                && g.target_system == target_system
                && g.source_version == source_version
                && g.target_version == target_version
        }) {
            Some(known) => {
                if known.unmapped.is_none() {
                    known.unmapped = unmapped;
                }
            }
            None => parsed_groups.push(ParsedMapGroup {
                source_system: source_system.clone(),
                target_system: target_system.clone(),
                source_version: source_version.clone(),
                target_version: target_version.clone(),
                unmapped,
            }),
        }
        let group_elements = group["element"].as_array().unwrap_or(&empty);

        for element in group_elements {
            let raw_source_code = element["code"].as_str().unwrap_or("").to_owned();
            let source_value_set = if raw_source_code.is_empty() {
                first_str(element, &["valueSet"])
            } else {
                None
            };
            if raw_source_code.is_empty() && source_value_set.is_none() {
                continue;
            }
            let targets = element["target"].as_array().unwrap_or(&empty);

            // HL7 terminology package sometimes encodes multiple source codes as a
            // comma-separated string (e.g. "unconfirmed, provisional"). Split them
            // so each code gets its own row in concept_map_elements.
            let mut source_codes: Vec<String> = raw_source_code
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            if source_value_set.is_some() {
                source_codes = vec![String::new()];
            }

            let mut base = serde_json::Map::new();
            if let Some(comment) = element_comment(element) {
                base.insert("sourceComment".into(), Value::String(comment.to_owned()));
            }
            if let Some(value_set) = source_value_set {
                base.insert("sourceValueSet".into(), Value::String(value_set.to_owned()));
            }
            if let Some(version) = &source_version {
                base.insert("sourceVersion".into(), Value::String(version.clone()));
            }
            if let Some(version) = &target_version {
                base.insert("targetVersion".into(), Value::String(version.clone()));
            }

            let mut push =
                |target_code: &str, equivalence: &str, extra: serde_json::Map<String, Value>| {
                    let extra = (!extra.is_empty()).then(|| Value::Object(extra).to_string());
                    for source_code in &source_codes {
                        elements.push(ParsedMapElement {
                            source_system: source_system.clone(),
                            source_code: source_code.clone(),
                            target_system: target_system.clone(),
                            target_code: target_code.to_owned(),
                            equivalence: equivalence.to_owned(),
                            extra: extra.clone(),
                        });
                    }
                };

            // "This code has no mapping" is R5's `noMap` on the element, and
            // in R4 a target whose equivalence is `unmatched`.
            let mut no_map = element["noMap"].as_bool() == Some(true);

            for target in targets {
                let target_code = target["code"].as_str().unwrap_or("");
                // R4 uses `equivalence`; R5 uses `relationship`. Accept either so
                // ConceptMap fixtures from either FHIR version import correctly.
                let equivalence = target["equivalence"]
                    .as_str()
                    .or_else(|| target["relationship"].as_str())
                    .unwrap_or("equivalent");
                if equivalence == "unmatched" {
                    no_map = true;
                    continue;
                }
                let target_value_set = if target_code.is_empty() {
                    first_str(target, &["valueSet"])
                } else {
                    None
                };
                if target_code.is_empty() && target_value_set.is_none() {
                    continue;
                }

                let mut extra = base.clone();
                if let Some(value_set) = target_value_set {
                    extra.insert("targetValueSet".into(), Value::String(value_set.to_owned()));
                }
                if let Some(comment) = first_str(target, &["comment"]) {
                    extra.insert("targetComment".into(), Value::String(comment.to_owned()));
                }
                for key in ["dependsOn", "product"] {
                    let attributes = normalise_attributes(&target[key], cm);
                    if !attributes.is_empty() {
                        extra.insert(key.into(), Value::Array(attributes));
                    }
                }
                push(target_code, equivalence, extra);
            }

            if no_map {
                let mut extra = base.clone();
                extra.insert("noMap".into(), Value::Bool(true));
                push("", "unmatched", extra);
            }
        }
    }

    Some(ParsedConceptMap {
        id,
        url: url.to_owned(),
        version: cm["version"].as_str().map(str::to_owned),
        name: cm["name"].as_str().map(str::to_owned),
        title: cm["title"].as_str().map(str::to_owned),
        source_uri,
        target_uri,
        status: cm["status"].as_str().unwrap_or("active").to_owned(),
        groups: parsed_groups,
        elements,
        resource_json: cm.clone(),
        authority_rank: AUTHORITY_UNKNOWN,
    })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_invalid_element_name_finds_nested_keys() {
        let valid = serde_json::json!({
            "resourceType": "CodeSystem",
            "_status": {"extension": [{"url": "http://example.org/e", "valueString": "x"}]},
            "concept": [{"code": "a", "property": [{"code": "p", "valueCode": "v"}]}]
        });
        assert_eq!(first_invalid_element_name(&valid), None);

        let top = serde_json::json!({"resourceType": "CodeSystem", "not a name": "x"});
        assert_eq!(first_invalid_element_name(&top), Some("not a name"));

        let nested = serde_json::json!({
            "resourceType": "CodeSystem",
            "concept": [{"code": "a"}, {"code": "b", "designation": [{"a/><b": 1}]}]
        });
        assert_eq!(first_invalid_element_name(&nested), Some("a/><b"));

        let empty = serde_json::json!({"resourceType": "ValueSet", "compose": {"": true}});
        assert_eq!(first_invalid_element_name(&empty), Some(""));
    }

    #[test]
    fn parse_bundle_skips_a_resource_with_a_key_that_is_not_an_element_name() {
        let data = serde_json::to_vec(&serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                {"resource": {
                    "resourceType": "CodeSystem",
                    "id": "bad",
                    "url": "http://example.org/bad",
                    "a/><injected": {"c": 1}
                }},
                {"resource": {
                    "resourceType": "ValueSet",
                    "id": "bad-vs",
                    "url": "http://example.org/bad-vs",
                    "compose": {"include": [{"system": "http://example.org/bad", "1st": true}]}
                }},
                {"resource": {
                    "resourceType": "CodeSystem",
                    "id": "good",
                    "url": "http://example.org/good"
                }},
                {"resource": {"resourceType": "Patient", "id": "p", "not a name": 1}}
            ]
        }))
        .unwrap();
        let parsed = parse_bundle(&data).unwrap();
        assert_eq!(parsed.code_systems.len(), 1);
        assert_eq!(parsed.code_systems[0].id, "good");
        assert!(parsed.value_sets.is_empty());
        assert_eq!(parsed.parse_errors.len(), 2, "{:?}", parsed.parse_errors);
        assert!(parsed.parse_errors[0].contains("CodeSystem 'bad' skipped"));
        assert!(parsed.parse_errors[0].contains("a/><injected"));
        assert!(parsed.parse_errors[1].contains("ValueSet 'bad-vs' skipped"));
        assert!(parsed.parse_errors[1].contains("\"1st\""));
    }

    #[test]
    fn an_overlong_invalid_key_is_quoted_truncated() {
        let key = "x ".repeat(500);
        let mut resource = serde_json::json!({
            "resourceType": "CodeSystem",
            "id": "long",
            "url": "http://example.org/long"
        });
        resource[key.as_str()] = Value::Bool(true);
        let data = serde_json::to_vec(&serde_json::json!({
            "resourceType": "Bundle",
            "entry": [{"resource": resource}]
        }))
        .unwrap();
        let parsed = parse_bundle(&data).unwrap();
        assert_eq!(parsed.parse_errors.len(), 1);
        assert!(parsed.parse_errors[0].len() < 200);
    }

    fn minimal_bundle() -> &'static [u8] {
        br#"{
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                {
                    "resource": {
                        "resourceType": "CodeSystem",
                        "id": "cs1",
                        "url": "http://example.org/cs",
                        "name": "TestCS",
                        "status": "active",
                        "content": "complete",
                        "concept": [
                            {
                                "code": "A", "display": "Alpha",
                                "concept": [
                                    { "code": "B", "display": "Beta",
                                      "concept": [{ "code": "C", "display": "Gamma" }]
                                    }
                                ]
                            }
                        ]
                    }
                },
                {
                    "resource": {
                        "resourceType": "ValueSet",
                        "id": "vs1",
                        "url": "http://example.org/vs",
                        "status": "active",
                        "compose": { "include": [{ "system": "http://example.org/cs" }] }
                    }
                },
                {
                    "resource": {
                        "resourceType": "ConceptMap",
                        "id": "cm1",
                        "url": "http://example.org/cm",
                        "status": "active",
                        "group": [{
                            "source": "http://example.org/src",
                            "target": "http://example.org/tgt",
                            "element": [{
                                "code": "A",
                                "target": [{ "code": "X", "equivalence": "equivalent" }]
                            }]
                        }]
                    }
                }
            ]
        }"#
    }

    #[test]
    fn parse_bundle_partitions_resources_correctly() {
        let parsed = parse_bundle(minimal_bundle()).unwrap();
        assert_eq!(parsed.code_systems.len(), 1);
        assert_eq!(parsed.value_sets.len(), 1);
        assert_eq!(parsed.concept_maps.len(), 1);
    }

    #[test]
    fn code_system_concepts_flattened_with_parents() {
        let parsed = parse_bundle(minimal_bundle()).unwrap();
        let cs = &parsed.code_systems[0];
        // A, B, C — three concepts total
        assert_eq!(cs.concepts.len(), 3);

        let a = cs.concepts.iter().find(|c| c.code == "A").unwrap();
        let b = cs.concepts.iter().find(|c| c.code == "B").unwrap();
        let c = cs.concepts.iter().find(|c| c.code == "C").unwrap();

        assert!(a.parent_code.is_none(), "A is a root concept");
        assert_eq!(b.parent_code.as_deref(), Some("A"));
        assert_eq!(c.parent_code.as_deref(), Some("B"));
    }

    #[test]
    fn value_set_compose_json_extracted() {
        let parsed = parse_bundle(minimal_bundle()).unwrap();
        let vs = &parsed.value_sets[0];
        assert!(vs.compose_json.is_some());
        let compose: serde_json::Value =
            serde_json::from_str(vs.compose_json.as_ref().unwrap()).unwrap();
        assert!(compose["include"].is_array());
    }

    #[test]
    fn concept_map_elements_flattened() {
        let parsed = parse_bundle(minimal_bundle()).unwrap();
        let cm = &parsed.concept_maps[0];
        assert_eq!(cm.elements.len(), 1);
        assert_eq!(cm.elements[0].source_code, "A");
        assert_eq!(cm.elements[0].target_code, "X");
        assert_eq!(cm.elements[0].equivalence, "equivalent");
    }

    /// R5 ConceptMap targets use `relationship` instead of R4's `equivalence`.
    /// The parser should accept either form so tx-ecosystem fixtures import
    /// regardless of which FHIR version they were authored against.
    #[test]
    fn concept_map_relationship_field_imports_as_equivalence() {
        let bundle = br#"{
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                {
                    "resource": {
                        "resourceType": "ConceptMap",
                        "url": "http://example.org/cm-r5",
                        "status": "active",
                        "group": [
                            {
                                "source": "http://example.org/src",
                                "target": "http://example.org/tgt",
                                "element": [
                                    {
                                        "code": "code-1",
                                        "target": [{
                                            "code": "code1",
                                            "relationship": "source-is-narrower-than-target"
                                        }]
                                    }
                                ]
                            }
                        ]
                    }
                }
            ]
        }"#;
        let parsed = parse_bundle(bundle).unwrap();
        assert_eq!(parsed.concept_maps.len(), 1);
        let elem = &parsed.concept_maps[0].elements[0];
        assert_eq!(elem.source_code, "code-1");
        assert_eq!(elem.target_code, "code1");
        assert_eq!(elem.equivalence, "source-is-narrower-than-target");
    }

    #[test]
    fn non_bundle_resource_returns_error() {
        let data = br#"{"resourceType":"Patient","id":"p1"}"#;
        let err = parse_bundle(data).unwrap_err();
        assert!(matches!(err, HtsError::InvalidRequest(_)));
    }

    #[test]
    fn invalid_json_returns_error() {
        let err = parse_bundle(b"not json").unwrap_err();
        assert!(matches!(err, HtsError::InvalidRequest(_)));
    }

    #[test]
    fn unknown_resource_types_are_skipped() {
        let data = br#"{
            "resourceType": "Bundle", "type": "collection",
            "entry": [{ "resource": { "resourceType": "Patient", "id": "p1" } }]
        }"#;
        let parsed = parse_bundle(data).unwrap();
        assert!(parsed.code_systems.is_empty());
        assert!(parsed.value_sets.is_empty());
        assert!(parsed.concept_maps.is_empty());
    }

    #[test]
    fn property_parent_edge_detected() {
        let data = br#"{
            "resourceType": "Bundle", "type": "collection",
            "entry": [{
                "resource": {
                    "resourceType": "CodeSystem",
                    "url": "http://example.org/cs",
                    "status": "active",
                    "content": "complete",
                    "concept": [{
                        "code": "CHILD",
                        "display": "Child",
                        "property": [{ "code": "parent", "valueCode": "ROOT" }]
                    }]
                }
            }]
        }"#;
        let parsed = parse_bundle(data).unwrap();
        let cs = &parsed.code_systems[0];
        let child = cs.concepts.iter().find(|c| c.code == "CHILD").unwrap();
        assert_eq!(child.parent_code, None);
        assert_eq!(child.edges().collect::<Vec<_>>(), [("ROOT", "CHILD")]);
        let parent_prop = child
            .properties
            .iter()
            .find(|p| p.code == "parent")
            .unwrap();
        assert_eq!(parent_prop.edge, Some(EdgeKind::Parent));
    }

    /// The edges of every concept of a code system, sorted.
    fn edges_of(code_system: Value) -> Vec<(String, String)> {
        let parsed = parse_code_system_value(&code_system).unwrap();
        let mut edges: Vec<(String, String)> = parsed
            .concepts
            .iter()
            .flat_map(|c| c.edges())
            .map(|(parent, child)| (parent.to_owned(), child.to_owned()))
            .collect();
        edges.sort();
        edges.dedup();
        edges
    }

    fn pairs(edges: &[(&str, &str)]) -> Vec<(String, String)> {
        edges
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect()
    }

    /// A property declared with the standard `parent` uri states the
    /// hierarchy under any code, once per value: a concept has as many
    /// parents as it states.
    #[test]
    fn a_property_declared_as_the_parent_property_states_edges() {
        let edges = edges_of(serde_json::json!({
            "resourceType": "CodeSystem", "url": "http://example.org/cs",
            "property": [{
                "code": "subsumedBy", "type": "code",
                "uri": "http://hl7.org/fhir/concept-properties#parent"
            }],
            "concept": [
                {"code": "A"}, {"code": "B"},
                {"code": "C", "property": [
                    {"code": "subsumedBy", "valueCode": "A"},
                    {"code": "subsumedBy", "valueCode": "B"},
                    {"code": "other", "valueCode": "A"}
                ]}
            ]
        }));
        assert_eq!(edges, pairs(&[("A", "C"), ("B", "C")]));
    }

    /// `child` properties, nesting and `parent` properties add up.
    #[test]
    fn nesting_and_both_properties_are_one_hierarchy() {
        let edges = edges_of(serde_json::json!({
            "resourceType": "CodeSystem", "url": "http://example.org/cs",
            "concept": [
                {"code": "A", "property": [{"code": "child", "valueCode": "D"}],
                 "concept": [{"code": "B"}]},
                {"code": "C", "property": [{"code": "parent", "valueCode": "A"}]},
                {"code": "D", "property": [
                    {"code": "parent", "valueCode": "A"},
                    {"code": "parent", "valueCode": "D"}
                ]}
            ]
        }));
        assert_eq!(edges, pairs(&[("A", "B"), ("A", "C"), ("A", "D")]));
    }

    /// In a code system that is not case sensitive a property value names
    /// the concept whatever case it is written in; the edge carries the
    /// stored spelling and the property keeps its value.
    #[test]
    fn an_edge_carries_the_stored_spelling_of_its_code() {
        let code_system = |case_sensitive: Value| {
            let mut cs = serde_json::json!({
                "resourceType": "CodeSystem", "url": "http://example.org/cs",
                "concept": [
                    {"code": "Top", "property": [{"code": "child", "valueCode": "LEAF"}]},
                    {"code": "Kid", "property": [{"code": "parent", "valueCode": "TOP"}]},
                    {"code": "Leaf"}
                ]
            });
            if !case_sensitive.is_null() {
                cs["caseSensitive"] = case_sensitive;
            }
            cs
        };
        for case_sensitive in [Value::Null, Value::Bool(false)] {
            assert_eq!(
                edges_of(code_system(case_sensitive)),
                pairs(&[("Top", "Kid"), ("Top", "Leaf")])
            );
        }
        assert_eq!(
            edges_of(code_system(Value::Bool(true))),
            pairs(&[("TOP", "Kid"), ("Top", "LEAF")])
        );
        let parsed = parse_code_system_value(&code_system(Value::Bool(false))).unwrap();
        let kid = parsed.concepts.iter().find(|c| c.code == "Kid").unwrap();
        assert_eq!(kid.properties[0].value, "TOP");
    }

    #[test]
    fn extract_property_value_handles_all_types() {
        let cases = [
            (serde_json::json!({"valueCode": "ABC"}), "code", "ABC"),
            (serde_json::json!({"valueBoolean": true}), "boolean", "true"),
            (serde_json::json!({"valueInteger": 42}), "integer", "42"),
            (
                serde_json::json!({"valueString": "hello"}),
                "string",
                "hello",
            ),
            (
                serde_json::json!({"valueDateTime": "2024-01-01"}),
                "dateTime",
                "2024-01-01",
            ),
        ];
        for (prop, expected_type, expected_value) in &cases {
            let (vt, v) = extract_property_value(prop);
            assert_eq!(vt, *expected_type);
            assert_eq!(v, *expected_value);
        }
    }

    #[test]
    fn scalar_values_keep_precedence_when_coding_is_also_present() {
        let cases = [
            ("valueCode", serde_json::json!("ABC"), "code", "ABC"),
            ("valueBoolean", serde_json::json!(false), "boolean", "false"),
            ("valueInteger", serde_json::json!(0), "integer", "0"),
            ("valueDecimal", serde_json::json!(1.25), "decimal", "1.25"),
            ("valueString", serde_json::json!("text"), "string", "text"),
            (
                "valueDateTime",
                serde_json::json!("2026-01-01"),
                "dateTime",
                "2026-01-01",
            ),
            ("value", serde_json::json!("text"), "string", "text"),
        ];
        for (field, value, expected_type, expected_value) in cases {
            let mut property = serde_json::json!({"valueCoding": {"code": "A"}});
            property[field] = value;
            assert_eq!(
                extract_property_value(&property),
                (expected_type.to_owned(), expected_value.to_owned()),
                "{field} must retain its existing precedence"
            );
        }
    }

    #[test]
    fn coding_property_preserves_the_complete_object() {
        let coding = serde_json::json!({
            "system": "http://example.org/target",
            "version": "2026",
            "code": "A",
            "display": "Alpha",
            "userSelected": true,
            "extension": [{"url": "http://example.org/note", "valueString": "detail"}]
        });
        let property = parse_property(
            &serde_json::json!({"code": "maps-to", "valueCoding": coding}),
            &HierarchyProperties::default(),
        )
        .unwrap();
        assert_eq!(property.value_type, "Coding");
        assert_eq!(
            serde_json::from_str::<Value>(&property.value).unwrap(),
            coding
        );
        assert_eq!(property.edge, None);
    }

    #[test]
    fn non_object_coding_properties_are_skipped() {
        for value in [
            Value::Null,
            serde_json::json!("A"),
            serde_json::json!(42),
            serde_json::json!(true),
            serde_json::json!([]),
        ] {
            assert!(
                parse_property(
                    &serde_json::json!({"code": "maps-to", "valueCoding": value}),
                    &HierarchyProperties::default(),
                )
                .is_none()
            );
        }
    }

    // ── ConceptMap groups, `unmapped`, noMap and value sets (#4129) ───────────

    fn map_extra(element: &ParsedMapElement) -> Value {
        element
            .extra
            .as_deref()
            .map(|text| serde_json::from_str(text).unwrap())
            .unwrap_or(Value::Null)
    }

    #[test]
    fn concept_map_groups_keep_their_versions_and_unmapped() {
        let cm = parse_concept_map_value(&serde_json::json!({
            "resourceType": "ConceptMap",
            "url": "http://example.org/cm",
            "sourceScopeUri": "http://example.org/vs/source",
            "targetScopeCanonical": "http://example.org/vs/target|2",
            "group": [
                {"source": "http://example.org/a|1.0", "target": "http://example.org/b",
                 "element": [{"code": "a1", "target": [{"code": "b1", "relationship": "equivalent"}]}],
                 "unmapped": {"mode": "fixed", "code": "b9", "display": "Nine",
                              "relationship": "related-to"}},
                {"source": "http://example.org/c", "sourceVersion": "3",
                 "target": "http://example.org/b", "targetVersion": "4",
                 "element": [{"code": "c1", "target": [{"code": "b1", "equivalence": "wider"}]}],
                 "unmapped": {"mode": "provided"}},
                {"source": "http://example.org/d", "target": "http://example.org/b",
                 "unmapped": {"mode": "other-map", "url": "http://example.org/other"}}
            ]
        }))
        .unwrap();
        assert_eq!(
            cm.source_uri.as_deref(),
            Some("http://example.org/vs/source")
        );
        assert_eq!(
            cm.target_uri.as_deref(),
            Some("http://example.org/vs/target|2")
        );
        assert_eq!(cm.groups.len(), 3);

        let unmapped = |group: &ParsedMapGroup| -> Value {
            serde_json::from_str(group.unmapped.as_deref().unwrap()).unwrap()
        };
        assert_eq!(cm.groups[0].source_system, "http://example.org/a");
        assert_eq!(cm.groups[0].source_version.as_deref(), Some("1.0"));
        assert_eq!(
            unmapped(&cm.groups[0]),
            serde_json::json!({"mode": "fixed", "code": "b9", "display": "Nine",
                               "relationship": "related-to"})
        );
        // R4 names: `sourceVersion`, and `provided` for `use-source-code`.
        assert_eq!(cm.groups[1].source_version.as_deref(), Some("3"));
        assert_eq!(cm.groups[1].target_version.as_deref(), Some("4"));
        assert_eq!(
            unmapped(&cm.groups[1]),
            serde_json::json!({"mode": "use-source-code"})
        );
        // R4 names the other map `url`. A group without elements is kept.
        assert_eq!(
            unmapped(&cm.groups[2]),
            serde_json::json!({"mode": "other-map", "otherMap": "http://example.org/other"})
        );
        // The code system URLs of the element rows carry no version.
        assert_eq!(cm.elements[0].source_system, "http://example.org/a");
    }

    #[test]
    fn concept_map_elements_keep_no_map_comments_and_value_sets() {
        let cm = parse_concept_map_value(&serde_json::json!({
            "resourceType": "ConceptMap",
            "url": "http://example.org/cm",
            "group": [{
                "source": "http://example.org/a", "target": "http://example.org/b",
                "element": [
                    {"code": "none", "noMap": true, "comment": "nothing fits"},
                    {"code": "old-none", "target": [{"equivalence": "unmatched"}]},
                    {"code": "set", "target": [
                        {"valueSet": "http://example.org/vs/b", "relationship": "equivalent",
                         "comment": "any of them"}]},
                    {"valueSet": "http://example.org/vs/a",
                     "target": [{"code": "b1", "relationship": "equivalent"}]}
                ]
            }]
        }))
        .unwrap();
        let row = |source: &str| {
            cm.elements
                .iter()
                .find(|element| element.source_code == source)
                .unwrap_or_else(|| panic!("no row for {source}"))
        };

        assert_eq!(row("none").target_code, "");
        assert_eq!(map_extra(row("none"))["noMap"], true);
        assert_eq!(map_extra(row("none"))["sourceComment"], "nothing fits");
        // R4 states "no mapping" as a target with `unmatched`.
        assert_eq!(row("old-none").target_code, "");
        assert_eq!(map_extra(row("old-none"))["noMap"], true);

        assert_eq!(row("set").target_code, "");
        assert_eq!(
            map_extra(row("set"))["targetValueSet"],
            "http://example.org/vs/b"
        );
        assert_eq!(map_extra(row("set"))["targetComment"], "any of them");

        let by_set = row("");
        assert_eq!(by_set.target_code, "b1");
        assert_eq!(
            map_extra(by_set)["sourceValueSet"],
            "http://example.org/vs/a"
        );
        // A plain mapping needs no `extra`.
        assert_eq!(cm.elements.len(), 4);
    }
}
