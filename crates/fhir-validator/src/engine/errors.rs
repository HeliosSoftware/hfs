//! The validation error model and — critically — every message template.
//!
//! The upstream FHIR Schema conformance suite compares error lists with exact
//! ordered deep-equality, message strings included. All message text lives in
//! this one file so the contract is pinned in a single place; the unit tests
//! at the bottom hold the literal strings copied from the fixtures and the
//! reference validator (`fhirschema-js/src/index.js`).

use serde::Serialize;
use serde_json::Value;

/// Stable error type strings — the cross-implementation contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorKind {
    /// A data key matched no element in any schema of the cooperative set.
    UnknownElement,
    /// A singular value was given where some layer declares `array: true`.
    NotArray,
    /// An array was given where every layer says singular.
    NotSingular,
    /// Wrong JSON container type (e.g. `required` applied to a non-object).
    Type,
    /// A key listed in `required` is absent.
    Required,
    /// A key listed in `excluded` is present.
    Excluded,
    /// Array shorter than `min`.
    Min,
    /// Array longer than `max`.
    Max,
    /// A slice's matched-item count violates its `min`/`max`.
    SliceCardinality,
    /// More than one branch of a choice group present at once.
    Choice,
    /// A present choice branch is not in an allowed `choices` list.
    ChoiceExcluded,
    /// Value not deeply equal to `fixed`.
    FixedValue,
    /// Value does not partially match `pattern`.
    PatternValue,
    /// A `severity: error` FHIRPath constraint evaluated to false.
    FhirpathConstraint,
    /// A coded value failed its required-strength ValueSet binding.
    TerminologyBinding,
    // ------------------------------------------------------------------
    // Helios extensions — not pinned by (and never triggered in) the
    // upstream conformance fixtures.
    // ------------------------------------------------------------------
    /// A primitive value failed its type-class or regex check.
    PrimitiveValue,
    /// A string value is longer than the element's `maxLength`.
    MaxLength,
    /// A value is below the element's `minValue[x]`.
    MinValue,
    /// A value is above the element's `maxValue[x]`.
    MaxValue,
    /// An array item matched no slice under `rules: closed`, or an unmatched
    /// item preceded matched items under `rules: openAtEnd`.
    SliceUnmatched,
    /// Matched items violate the declared slice order (`ordered: true`).
    SliceOrder,
    /// An array item matched more than one slice of one slicing. A reslice
    /// and its parent count as one match (#3404).
    SliceAmbiguous,
    /// A referenced schema (root, `base`, or complex `type`) could not be
    /// resolved. The reference validator throws here; we report and continue.
    UnknownSchema,
    /// A profile named in `meta.profile` or the caller's profile list could
    /// not be resolved.
    UnknownProfile,
    /// A known extension used outside its declared context (#615). Always
    /// warning severity: context matching is conservative and ad-hoc
    /// extensions must stay permissive.
    ExtensionContext,
    /// A reference names a resource type its element does not allow
    /// (`refers`, #3612).
    ReferenceTarget,
    /// A JSON object has no properties. FHIR JSON objects are never empty
    /// (#3973). The FHIR Schema reference validator has no matching kind.
    EmptyObject,
    /// A JSON array has no items. FHIR JSON arrays are never empty (#3973).
    /// The FHIR Schema reference validator has no matching kind.
    EmptyArray,
}

/// Issue severity. Internal only — deliberately not serialized, so the
/// conformance error shape stays exactly `{type, path, message, ...extra}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Severity {
    #[default]
    Error,
    Warning,
}

/// One validation issue, shaped for the conformance contract.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ValidationError {
    #[serde(rename = "type")]
    pub kind: ErrorKind,
    /// Dot-joined location rooted at the resource type, numeric array
    /// indices as bare numbers: `Bundle.entry.0.resource.extra`.
    pub path: String,
    pub message: String,
    /// Structured extras carried by some kinds (`constraint` id,
    /// `binding` object).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
    /// Internal severity; REST maps it onto OperationOutcome.
    #[serde(skip)]
    pub severity: Severity,
}

impl ValidationError {
    pub fn new(kind: ErrorKind, path: String, message: String) -> Self {
        Self {
            kind,
            path,
            message,
            extra: serde_json::Map::new(),
            severity: Severity::Error,
        }
    }

    pub fn with_severity(mut self, severity: Severity) -> Self {
        self.severity = severity;
        self
    }

    pub fn with_extra(mut self, key: &str, value: Value) -> Self {
        self.extra.insert(key.to_string(), value);
        self
    }
}

// ---------------------------------------------------------------------
// Message templates — the single source of truth.
//
// Templates marked [pinned] are exercised verbatim by the upstream fixtures
// and must not change. Templates marked [reference] reproduce the reference
// validator's wording for keywords no fixture exercises yet. Templates
// marked [helios] are our own.
// ---------------------------------------------------------------------

/// [pinned] `{key} is unknown`
pub(crate) fn msg_unknown_element(key: &str) -> String {
    format!("{key} is unknown")
}

/// [pinned] `{key} is not array`
pub(crate) fn msg_not_array(key: &str) -> String {
    format!("{key} is not array")
}

/// [pinned] `{key} is not singular`
pub(crate) fn msg_not_singular(key: &str) -> String {
    format!("{key} is not singular")
}

/// [pinned] `{key} is required`
pub(crate) fn msg_required(key: &str) -> String {
    format!("{key} is required")
}

/// [reference] `excluded property {key} is present`
pub(crate) fn msg_excluded(key: &str) -> String {
    format!("excluded property {key} is present")
}

/// [reference] `expected object got {json_type}` — the `required`/`excluded`
/// wording (no comma).
pub(crate) fn msg_expected_object_no_comma(json_type: &str) -> String {
    format!("expected object got {json_type}")
}

/// [reference] `expected object, got {json_type}` — the `elements` wording
/// (with comma). Yes, the two differ only by a comma; both are contract.
pub(crate) fn msg_expected_object_comma(json_type: &str) -> String {
    format!("expected object, got {json_type}")
}

/// [reference] `expected {min} > {actual_len}`
pub(crate) fn msg_extension_context(url: &str, at: &str, contexts: &[String]) -> String {
    format!(
        "extension {url} is not declared for use at {at}; its contexts are [{}]",
        contexts.join(", ")
    )
}

pub(crate) fn msg_min(min: u64, actual_len: usize) -> String {
    format!("expected {min} > {actual_len}")
}

/// [reference] `expected {max} < {actual_len}`
pub(crate) fn msg_max(max: u64, actual_len: usize) -> String {
    format!("expected {max} < {actual_len}")
}

/// [pinned] `only one choice for {group} allowed, but multiple found: {a, b}`
pub(crate) fn msg_choice(group: &str, branches: &[String]) -> String {
    format!(
        "only one choice for {group} allowed, but multiple found: {}",
        branches.join(", ")
    )
}

/// [pinned] `{key} is excluded choice`
pub(crate) fn msg_choice_excluded(key: &str) -> String {
    format!("{key} is excluded choice")
}

/// [pinned] `Slice defines the following min cardinality: '{min}', actual cardinality: '{n}'`
pub(crate) fn msg_slice_min(min: u64, actual: u64) -> String {
    format!("Slice defines the following min cardinality: '{min}', actual cardinality: '{actual}'")
}

/// [pinned] `Slice defines the following max cardinality: '{max}', actual cardinality: '{n}'`
pub(crate) fn msg_slice_max(max: u64, actual: u64) -> String {
    format!("Slice defines the following max cardinality: '{max}', actual cardinality: '{actual}'")
}

/// Render a value for message text: bare strings (like the reference
/// validator's template interpolation), compact JSON for everything else.
pub(crate) fn render_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// [helios] fixed-value mismatch. Matches the reference wording for scalars;
/// composites render as compact JSON (the reference coerces JS objects to
/// `[object Object]`, which no fixture pins).
pub(crate) fn msg_fixed_value(expected: &Value, actual: &Value) -> String {
    format!(
        "Expected value to be exactly equal to 'fixed' pattern '{}', but got: '{}'",
        render_value(expected),
        render_value(actual)
    )
}

/// [helios] pattern-value mismatch (same rendering rationale as fixed).
pub(crate) fn msg_pattern_value(expected: &Value, actual: &Value) -> String {
    format!(
        "Expected value to match 'pattern' '{}', but got: '{}'",
        render_value(expected),
        render_value(actual)
    )
}

/// [helios] `rules: closed` violation, at the unmatched item's path.
pub(crate) fn msg_slice_closed_unmatched() -> String {
    "item does not match any slice in closed slicing".to_string()
}

/// [helios] `rules: openAtEnd` violation, at the unmatched item's path.
pub(crate) fn msg_slice_open_at_end() -> String {
    "unmatched item must be at the end of the array (openAtEnd slicing)".to_string()
}

/// [helios] A `closed` or `openAtEnd` violation the engine cannot confirm:
/// the item may belong to a slice it has no way to match (#3724). Reported
/// as a warning, at the item's path.
pub(crate) fn msg_slice_unmatched_unjudged(rule: &str, matchless: &[&str]) -> String {
    let slices = matchless
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let noun = if matchless.len() == 1 {
        "slice"
    } else {
        "slices"
    };
    format!(
        "item does not match any slice the validator can evaluate ({rule} slicing); \
         {noun} {slices} cannot be matched"
    )
}

/// [helios] `ordered: true` violation, at the out-of-order item's path.
pub(crate) fn msg_slice_order(slice: &str) -> String {
    format!("slice '{slice}' is out of order (ordered slicing)")
}

/// [helios] an item matched more than one independent slice, at the item's
/// path. `slices` are the slice names, in declaration order.
pub(crate) fn msg_slice_ambiguous(slices: &[&str]) -> String {
    let names = slices
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("item matches more than one slice: {names}")
}

/// [helios] a primitive value has the wrong JSON type class.
pub(crate) fn msg_primitive_type(type_name: &str, json_type: &str) -> String {
    format!("expected {type_name}, got {json_type}")
}

/// [helios] an integer-class value lies outside the type's range.
pub(crate) fn msg_primitive_range(type_name: &str, value: i128, min: i64, max: i64) -> String {
    format!("value {value} is outside the range of {type_name} ({min} to {max})")
}

/// [helios] as [`msg_primitive_range`], for a value too large to hold as a
/// number: it is quoted from the resource as written.
pub(crate) fn msg_primitive_range_text(type_name: &str, value: &str, min: i64, max: i64) -> String {
    format!("value {value} is outside the range of {type_name} ({min} to {max})")
}

/// [helios] a `dateTime`, `instant` or `time` value has a seconds field of 60.
pub(crate) fn msg_primitive_leap_second(type_name: &str, value: &str) -> String {
    format!(
        "value '{value}' is a {type_name} with a leap second (seconds of 60), which is not supported"
    )
}

/// [helios] a primitive string value failed the type's regex.
pub(crate) fn msg_primitive_regex(type_name: &str, value: &str) -> String {
    format!("value '{value}' is not a valid {type_name}")
}

/// [helios] a string value longer than the element's `maxLength`.
pub(crate) fn msg_max_length(max: u64, actual: usize) -> String {
    format!("string length {actual} exceeds maxLength {max}")
}

/// [helios] a value below the element's `minValue[x]`.
pub(crate) fn msg_min_value(min: &Value, actual: &Value) -> String {
    format!(
        "value '{}' is less than minValue '{}'",
        render_bounded(actual),
        render_bounded(min)
    )
}

/// [helios] a value above the element's `maxValue[x]`.
pub(crate) fn msg_max_value(max: &Value, actual: &Value) -> String {
    format!(
        "value '{}' is greater than maxValue '{}'",
        render_bounded(actual),
        render_bounded(max)
    )
}

/// A compared value for a bound message: a Quantity as its value and unit
/// (`11 mg`), so the rest of the object does not reach the message; anything
/// else as [`render_value`].
fn render_bounded(v: &Value) -> String {
    let Some(value) = v.get("value").filter(|value| value.is_number()) else {
        return render_value(v);
    };
    match v
        .get("code")
        .or_else(|| v.get("unit"))
        .and_then(Value::as_str)
    {
        Some(unit) => format!("{value} {unit}"),
        None => value.to_string(),
    }
}

/// [reference] `FHIRPath constraint {id} error: {human}` — the wording of
/// the reference validator, including its fallback when `human` is absent.
pub(crate) fn msg_fhirpath_constraint(id: &str, human: Option<&str>) -> String {
    format!(
        "FHIRPath constraint {id} error: {}",
        human.unwrap_or("property \"human\" is not provided")
    )
}

/// [reference] terminology-binding failure wording.
pub(crate) fn msg_terminology_binding(value: &Value, value_set: &str) -> String {
    format!(
        "Provided coded value '{}' does not pass validation against the following valueset: '{value_set}'",
        render_value(value)
    )
}

/// [helios] the terminology service could not be reached / errored.
pub(crate) fn msg_terminology_unavailable(value_set: &str, detail: &str) -> String {
    format!("terminology validation against '{value_set}' could not be performed: {detail}")
}

/// [helios] constraint evaluation itself failed (parse error, non-boolean
/// result, evaluation error).
pub(crate) fn msg_constraint_not_evaluable(id: &str, detail: &str) -> String {
    format!("FHIRPath constraint {id} could not be evaluated: {detail}")
}

/// [helios] the resource could not be loaded for constraint evaluation, so
/// none of its FHIRPath constraints ran.
pub(crate) fn msg_constraints_not_run(detail: &str) -> String {
    format!("FHIRPath constraints were not evaluated: {detail}")
}

/// [helios] the evaluator ran out of its time budget for the resource
/// before reaching, or while evaluating, `count` of its `total` FHIRPath
/// constraints.
pub(crate) fn msg_constraints_not_reached(count: usize, total: usize, detail: &str) -> String {
    format!("{count} of {total} FHIRPath constraints were not evaluated: {detail}")
}

/// [helios] a schema reference could not be resolved (reference validator
/// throws `could not resolve ["…"]`; we report and continue).
pub(crate) fn msg_unknown_schema(reference: &str) -> String {
    format!("could not resolve schema '{reference}'")
}

/// [helios] a chain of schema references is longer than the walk follows.
pub(crate) fn msg_schema_chain_too_deep(reference: &str, limit: usize) -> String {
    format!(
        "schema '{reference}' is reached through more than {limit} chained base, type or \
         contentReference links and was not applied"
    )
}

/// [helios] a reference names a resource type the element does not allow.
pub(crate) fn msg_reference_target(target: &str, allowed: &[String]) -> String {
    format!(
        "a reference to {target} is not allowed here; allowed target types are: {}",
        allowed.join(", ")
    )
}

/// [helios] FHIR JSON: objects are never empty.
pub(crate) fn msg_empty_object() -> String {
    "object must have some content".to_string()
}

/// [helios] FHIR JSON: arrays are never empty.
pub(crate) fn msg_empty_array() -> String {
    "array must not be empty".to_string()
}

/// [helios] a profile reference could not be resolved.
pub(crate) fn msg_unknown_profile(reference: &str) -> String {
    format!("could not resolve profile '{reference}'")
}

/// [helios] a canonical pins a version other than the one loaded under its
/// URL; the loaded one is applied (#3976).
pub(crate) fn msg_version_not_loaded(reference: &str, requested: &str, loaded: &str) -> String {
    let url = crate::resolver::strip_canonical_version(reference);
    format!("version {requested} of '{url}' is not loaded; version {loaded} is applied instead")
}

/// The reference validator's JSON type vocabulary (`getType`).
pub(crate) fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Null => "null",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Literal strings copied from the upstream fixtures — the [pinned] set.
    #[test]
    fn pinned_messages_match_fixture_literals() {
        assert_eq!(msg_unknown_element("unknown"), "unknown is unknown");
        assert_eq!(msg_not_array("multielement"), "multielement is not array");
        assert_eq!(msg_not_singular("status"), "status is not singular");
        assert_eq!(
            msg_required("anotherRequiredElement"),
            "anotherRequiredElement is required"
        );
        assert_eq!(
            msg_choice("choice", &["choiceString".into(), "choiceInteger".into()]),
            "only one choice for choice allowed, but multiple found: choiceString, choiceInteger"
        );
        assert_eq!(
            msg_choice_excluded("choiceInteger"),
            "choiceInteger is excluded choice"
        );
        assert_eq!(
            msg_slice_min(1, 0),
            "Slice defines the following min cardinality: '1', actual cardinality: '0'"
        );
        assert_eq!(
            msg_slice_max(1, 2),
            "Slice defines the following max cardinality: '1', actual cardinality: '2'"
        );
    }

    /// Literal strings copied from fhirschema-js/src/index.js — the
    /// [reference] set (no fixture exercises them yet).
    #[test]
    fn reference_messages_match_source_literals() {
        assert_eq!(
            msg_expected_object_no_comma("string"),
            "expected object got string"
        );
        assert_eq!(
            msg_expected_object_comma("string"),
            "expected object, got string"
        );
        assert_eq!(
            msg_excluded("gender"),
            "excluded property gender is present"
        );
        assert_eq!(msg_min(1, 0), "expected 1 > 0");
        assert_eq!(msg_max(2, 3), "expected 2 < 3");
    }

    /// Helios-owned wording, pinned here and by the extended fixtures.
    #[test]
    fn helios_messages_match_extended_fixture_literals() {
        assert_eq!(
            msg_fixed_value(&json!("male"), &json!("female")),
            "Expected value to be exactly equal to 'fixed' pattern 'male', but got: 'female'"
        );
        assert_eq!(
            msg_pattern_value(&json!({"system": "http://x"}), &json!({"text": "M"})),
            "Expected value to match 'pattern' '{\"system\":\"http://x\"}', but got: '{\"text\":\"M\"}'"
        );
        assert_eq!(
            msg_slice_closed_unmatched(),
            "item does not match any slice in closed slicing"
        );
        assert_eq!(
            msg_slice_open_at_end(),
            "unmatched item must be at the end of the array (openAtEnd slicing)"
        );
        assert_eq!(
            msg_slice_unmatched_unjudged("closed", &["range"]),
            "item does not match any slice the validator can evaluate (closed slicing); \
             slice 'range' cannot be matched"
        );
        assert_eq!(
            msg_slice_unmatched_unjudged("openAtEnd", &["a", "b"]),
            "item does not match any slice the validator can evaluate (openAtEnd slicing); \
             slices 'a', 'b' cannot be matched"
        );
        assert_eq!(
            msg_slice_order("home"),
            "slice 'home' is out of order (ordered slicing)"
        );
        assert_eq!(
            msg_slice_ambiguous(&["A", "B"]),
            "item matches more than one slice: 'A', 'B'"
        );
        assert_eq!(
            msg_slice_ambiguous(&["A", "B", "C"]),
            "item matches more than one slice: 'A', 'B', 'C'"
        );
        assert_eq!(
            serde_json::to_value(ErrorKind::SliceUnmatched).unwrap(),
            json!("slice-unmatched")
        );
        assert_eq!(
            serde_json::to_value(ErrorKind::SliceOrder).unwrap(),
            json!("slice-order")
        );
        assert_eq!(
            serde_json::to_value(ErrorKind::SliceAmbiguous).unwrap(),
            json!("slice-ambiguous")
        );
    }

    #[test]
    fn bound_messages_render_a_quantity_as_value_and_unit() {
        let ucum = |v: u32| {
            json!({
                "value": v, "unit": "milligram",
                "system": "http://unitsofmeasure.org", "code": "mg",
                "extension": [{ "url": "http://example.org/x", "valueString": "not in the message" }]
            })
        };
        assert_eq!(
            msg_max_value(&ucum(10), &ucum(11)),
            "value '11 mg' is greater than maxValue '10 mg'"
        );
        assert_eq!(
            msg_min_value(
                &json!({ "value": 1, "unit": "tablet" }),
                &json!({ "value": 0, "unit": "tablet" })
            ),
            "value '0 tablet' is less than minValue '1 tablet'"
        );
        assert_eq!(
            msg_min_value(&json!("2020-01-01"), &json!("2019-12-31")),
            "value '2019-12-31' is less than minValue '2020-01-01'"
        );
    }

    #[test]
    fn serializes_to_conformance_shape() {
        let err = ValidationError::new(
            ErrorKind::UnknownElement,
            "Patient.unknown".into(),
            msg_unknown_element("unknown"),
        );
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            json!({
                "type": "unknown-element",
                "path": "Patient.unknown",
                "message": "unknown is unknown"
            })
        );
    }

    #[test]
    fn kebab_case_kind_strings() {
        for (kind, s) in [
            (ErrorKind::UnknownElement, "unknown-element"),
            (ErrorKind::NotArray, "not-array"),
            (ErrorKind::NotSingular, "not-singular"),
            (ErrorKind::Type, "type"),
            (ErrorKind::SliceCardinality, "slice-cardinality"),
            (ErrorKind::ChoiceExcluded, "choice-excluded"),
            (ErrorKind::FixedValue, "fixed-value"),
            (ErrorKind::PatternValue, "pattern-value"),
            (ErrorKind::MaxLength, "max-length"),
            (ErrorKind::MinValue, "min-value"),
            (ErrorKind::MaxValue, "max-value"),
            (ErrorKind::FhirpathConstraint, "fhirpath-constraint"),
            (ErrorKind::TerminologyBinding, "terminology-binding"),
            (ErrorKind::ReferenceTarget, "reference-target"),
            (ErrorKind::EmptyObject, "empty-object"),
            (ErrorKind::EmptyArray, "empty-array"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(s));
        }
    }

    #[test]
    fn extra_fields_flatten() {
        let err = ValidationError::new(
            ErrorKind::FhirpathConstraint,
            "Patient".into(),
            "FHIRPath constraint pat-1 error: must have a name".into(),
        )
        .with_extra("constraint", json!("pat-1"));
        let v = serde_json::to_value(&err).unwrap();
        assert_eq!(v["constraint"], json!("pat-1"));
        assert!(v.get("severity").is_none(), "severity must not serialize");
    }
}
