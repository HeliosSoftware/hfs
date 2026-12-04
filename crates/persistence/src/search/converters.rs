//! Value Converters for Search Index.
//!
//! Converts FHIRPath evaluation results into index-friendly values.
//! Each FHIR data type is mapped to appropriate index columns.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{DatePrecision, SearchParamType, strip_reference_version};

use super::errors::ExtractionError;

/// The token `system` stored for an element that has no system of its own
/// because FHIR makes it implicit: a `code` primitive, a bare JSON string
/// whose system "is defined in the value set" of the element's binding (#1379).
///
/// The index does not know that binding, so it cannot store the real system.
/// It stores this marker instead, and a `system|code` search accepts a marked
/// row whatever system it names — see [`implicit_system_candidates`]. Where the
/// spec implies one system for the element, a query naming another never
/// reaches a backend as such: see [`super::implied_system`] (#1395). A
/// `Coding` that merely lacks a `system` is NOT marked (its system stays
/// `None`) and keeps failing `system|code`, which is the distinction the
/// marker exists to draw.
///
/// The value contains spaces on purpose: a FHIR `uri` cannot (`\S*`), so no
/// valid `Coding.system` or `Identifier.system` can collide with it.
///
/// Rows indexed before the marker existed have no system at all, exactly like
/// a system-less `Coding`; they keep their old behaviour until the resource is
/// reindexed.
pub const IMPLICIT_TOKEN_SYSTEM: &str = "urn:x-helios:implicit code system";

/// The stored systems a `system|code` search for `system` must accept: the
/// system itself, and the [`IMPLICIT_TOKEN_SYSTEM`] marker.
pub fn implicit_system_candidates(system: &str) -> [&str; 2] {
    [system, IMPLICIT_TOKEN_SYSTEM]
}

/// A value extracted and converted for the search index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IndexValue {
    /// String value for string parameters.
    String(String),

    /// Token value (code with optional system).
    Token {
        /// Code system URI (e.g., "http://loinc.org").
        system: Option<String>,
        /// Code value. Empty for display-only text (`CodeableConcept.text`, or
        /// the display of a Coding that has nothing else), and for an
        /// Identifier with a system and no value or a Coding with a system and
        /// no code, which only `[system]|` matches (#2965).
        code: String,
        /// Display text (Coding.display, CodeableConcept.text or
        /// Identifier.type.text) for :text modifier.
        display: Option<String>,
        /// Identifier type system (for :of-type modifier).
        identifier_type_system: Option<String>,
        /// Identifier type code (for :of-type modifier).
        identifier_type_code: Option<String>,
    },

    /// Date/DateTime value with precision tracking: the range `[value, end)`
    /// it covers (#1391).
    Date {
        /// ISO 8601 formatted date/time: where the range starts. A `Period`
        /// without a `start` holds [`super::date_value::OPEN_START`].
        value: String,
        /// The precision of the original value.
        precision: DatePrecision,
        /// Where the range ends. Absent from values serialized before #1391,
        /// which were all points.
        #[serde(default)]
        end: DateEnd,
    },

    /// Numeric value.
    Number(f64),

    /// Quantity value with optional unit.
    Quantity {
        /// Numeric value.
        value: f64,
        /// Unit string (e.g., "kg", "mmHg").
        unit: Option<String>,
        /// Unit system URI (e.g., "http://unitsofmeasure.org").
        system: Option<String>,
        /// Unit code (e.g., "kg").
        code: Option<String>,
        /// Upper bound of the interval the row covers (#2602). `value` is
        /// the lower bound; a `Quantity`/`Age` is a point.
        #[serde(default)]
        high: QuantityHigh,
    },

    /// Reference to another resource.
    Reference {
        /// Reference string (e.g., "Patient/123").
        reference: String,
        /// Resource type if known.
        resource_type: Option<String>,
        /// Resource ID if extractable.
        resource_id: Option<String>,
        /// Display text (`Reference.display`), for the `:text`/`:code-text`/
        /// `:text-advanced` modifiers on reference parameters.
        display: Option<String>,
    },

    /// URI value.
    Uri(String),
}

/// Where the range of an [`IndexValue::Date`] ends (#1391). A backend turns
/// it into an instant with [`super::date_value::indexed_end`] or
/// [`super::date_value::indexed_range`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DateEnd {
    /// A `date` or `dateTime`: the range is one unit of its own precision, so
    /// `2020-06` ends on July 1st.
    #[default]
    Precision,
    /// An `instant`: a point, "an interval with an effective width of 0"
    /// (<https://hl7.org/fhir/R4/search.html#date>), whatever precision it is
    /// written to. The range is one unit of the backend's storage resolution,
    /// so `10:00:00Z` ends at `10:00:00.001` on a millisecond backend, not at
    /// `10:00:01` (#2962).
    Point,
    /// The `end` of a `Period`, as written; the range ends where the range of
    /// that value does, so `end: "2020-06"` also ends on July 1st.
    At(String),
    /// A `Period` without an `end`: the range is open above.
    Open,
}

/// Where the interval of an [`IndexValue::Quantity`] ends (#2602). The lower
/// bound is the row's `value`; a `Range` without `low` stores
/// [`super::range::QUANTITY_OPEN_LOW`] there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum QuantityHigh {
    /// A point value (`Quantity`, `Age`, ...): high equals `value`.
    #[default]
    Point,
    /// The `high` of a `Range`.
    At(f64),
    /// A `Range` without `high`: open above.
    Open,
}

impl QuantityHigh {
    /// The stored upper bound for a row whose lower bound is `value`.
    pub fn resolve(self, value: f64) -> f64 {
        match self {
            QuantityHigh::Point => value,
            QuantityHigh::At(h) => h,
            QuantityHigh::Open => super::range::QUANTITY_OPEN_HIGH,
        }
    }
}

impl IndexValue {
    /// The closed interval `(low, high)` an [`IndexValue::Quantity`] covers,
    /// with open sides as the finite sentinels. `None` for other variants.
    pub fn indexed_quantity_range(&self) -> Option<(f64, f64)> {
        match self {
            IndexValue::Quantity { value, high, .. } => Some((*value, high.resolve(*value))),
            _ => None,
        }
    }

    /// Creates a string index value.
    pub fn string(s: impl Into<String>) -> Self {
        IndexValue::String(s.into())
    }

    /// Creates a token index value with system and code.
    pub fn token(system: Option<String>, code: impl Into<String>) -> Self {
        IndexValue::Token {
            system,
            code: code.into(),
            display: None,
            identifier_type_system: None,
            identifier_type_code: None,
        }
    }

    /// Creates a token index value with code only.
    pub fn token_code(code: impl Into<String>) -> Self {
        IndexValue::Token {
            system: None,
            code: code.into(),
            display: None,
            identifier_type_system: None,
            identifier_type_code: None,
        }
    }

    /// Creates a token index value for a `code` primitive, whose system is
    /// implicit: see [`IMPLICIT_TOKEN_SYSTEM`].
    pub fn token_implicit_system(code: impl Into<String>) -> Self {
        Self::token(Some(IMPLICIT_TOKEN_SYSTEM.to_string()), code)
    }

    /// Creates a token index value with display text for :text modifier.
    pub fn token_with_display(
        system: Option<String>,
        code: impl Into<String>,
        display: Option<String>,
    ) -> Self {
        IndexValue::Token {
            system,
            code: code.into(),
            display,
            identifier_type_system: None,
            identifier_type_code: None,
        }
    }

    /// Creates a token index value for identifiers with type information for :of-type modifier.
    pub fn identifier_with_type(
        system: Option<String>,
        value: impl Into<String>,
        type_system: Option<String>,
        type_code: Option<String>,
    ) -> Self {
        IndexValue::Token {
            system,
            code: value.into(),
            display: None,
            identifier_type_system: type_system,
            identifier_type_code: type_code,
        }
    }

    /// Creates a token index value for display-only text (e.g., CodeableConcept.text).
    /// This is used when there's only display text without a code.
    pub fn token_display_only(display: impl Into<String>) -> Self {
        IndexValue::Token {
            system: None,
            code: String::new(), // Empty code for display-only
            display: Some(display.into()),
            identifier_type_system: None,
            identifier_type_code: None,
        }
    }

    /// Creates a date index value for a `date` or `dateTime`, whose range is
    /// one unit of its own precision.
    pub fn date(value: impl Into<String>) -> Self {
        let value = value.into();
        let precision = DatePrecision::from_date_string(&value);
        IndexValue::Date {
            value,
            precision,
            end: DateEnd::Precision,
        }
    }

    /// Creates a date index value for an `instant`: the point
    /// [`DateEnd::Point`] (#2962).
    ///
    /// An `instant` "SHALL" be written at least to the second
    /// (<https://hl7.org/fhir/R4/datatypes.html#instant>). A value written
    /// more coarsely is not a valid `instant`, so it keeps the range of what
    /// it does say, as [`Self::date`] gives it: `2020-01-01` is still the whole
    /// day.
    pub fn instant(value: impl Into<String>) -> Self {
        Self::date(value).into_instant()
    }

    /// This value read as an `instant` (see [`Self::instant`]): a `date` value
    /// with second or finer precision becomes a point. Anything else is
    /// returned unchanged.
    pub fn into_instant(self) -> Self {
        match self {
            IndexValue::Date {
                value,
                precision: precision @ (DatePrecision::Second | DatePrecision::Millisecond),
                end: DateEnd::Precision,
            } => IndexValue::Date {
                value,
                precision,
                end: DateEnd::Point,
            },
            other => other,
        }
    }

    /// Creates a date index value for a `Period` running from `start` to the
    /// end of `end`, either side open when `None` (#1391). `None` when both
    /// are: a `Period` with neither bound says nothing to search on.
    ///
    /// The precision recorded is the start's, or the end's when there is no
    /// start.
    pub fn date_range(start: Option<&str>, end: Option<&str>) -> Option<Self> {
        let precision = DatePrecision::from_date_string(start.or(end)?);
        Some(IndexValue::Date {
            value: start.unwrap_or(super::date_value::OPEN_START).to_string(),
            precision,
            end: end.map_or(DateEnd::Open, |end| DateEnd::At(end.to_string())),
        })
    }

    /// Creates a number index value.
    pub fn number(value: f64) -> Self {
        IndexValue::Number(value)
    }

    /// Creates a quantity index value.
    pub fn quantity(value: f64, unit: Option<String>, system: Option<String>) -> Self {
        IndexValue::Quantity {
            value,
            unit: unit.clone(),
            system,
            code: unit,
            high: QuantityHigh::Point,
        }
    }

    /// Creates a reference index value (no display text).
    pub fn reference(reference: impl Into<String>) -> Self {
        Self::reference_with_display(reference, None)
    }

    /// Creates a reference index value with optional `Reference.display` text.
    pub fn reference_with_display(reference: impl Into<String>, display: Option<String>) -> Self {
        let reference = reference.into();
        let (resource_type, resource_id) = parse_reference(&reference);

        IndexValue::Reference {
            reference,
            resource_type,
            resource_id,
            display,
        }
    }

    /// Creates a URI index value.
    pub fn uri(uri: impl Into<String>) -> Self {
        IndexValue::Uri(uri.into())
    }

    /// Returns the string value if this is a String variant.
    pub fn as_string(&self) -> Option<&str> {
        match self {
            IndexValue::String(s) => Some(s),
            _ => None,
        }
    }

    /// Returns the parameter type this value is appropriate for.
    pub fn param_type(&self) -> SearchParamType {
        match self {
            IndexValue::String(_) => SearchParamType::String,
            IndexValue::Token { .. } => SearchParamType::Token,
            IndexValue::Date { .. } => SearchParamType::Date,
            IndexValue::Number(_) => SearchParamType::Number,
            IndexValue::Quantity { .. } => SearchParamType::Quantity,
            IndexValue::Reference { .. } => SearchParamType::Reference,
            IndexValue::Uri(_) => SearchParamType::Uri,
        }
    }
}

/// Parses a reference string into (resource_type, resource_id).
///
/// A `?query`, `#fragment` and a `/_history/<vid>` suffix are dropped first, so
/// a versioned reference parses to its target `Type/id` exactly like the
/// unversioned form (#2495). A relative value must have exactly the `Type/id`
/// shape; an absolute one takes the last two path segments and needs a base
/// before them.
fn parse_reference(reference: &str) -> (Option<String>, Option<String>) {
    let without_suffix = reference.split(['?', '#']).next().unwrap_or("");
    let base = strip_reference_version(without_suffix);

    // Handle URL references (e.g., "http://example.com/fhir/Patient/123")
    if let Some(rest) = base
        .strip_prefix("http://")
        .or_else(|| base.strip_prefix("https://"))
    {
        let mut segments = rest.rsplit('/');
        if let (Some(id), Some(resource_type), Some(_base)) =
            (segments.next(), segments.next(), segments.next())
            && !id.is_empty()
            && !resource_type.is_empty()
        {
            return (Some(resource_type.to_string()), Some(id.to_string()));
        }
        return (None, None);
    }

    // Handle relative references (e.g., "Patient/123")
    let parts: Vec<&str> = base.split('/').collect();
    if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
        return (Some(parts[0].to_string()), Some(parts[1].to_string()));
    }

    (None, None)
}

/// Converter for transforming JSON values to index values.
pub struct ValueConverter;

impl ValueConverter {
    /// Converts a JSON value to index values based on the target parameter type.
    ///
    /// May return multiple values for arrays or complex types.
    pub fn convert(
        value: &Value,
        target_type: SearchParamType,
        param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        match value {
            Value::Array(arr) => {
                let mut results = Vec::new();
                for item in arr {
                    results.extend(Self::convert_single(item, target_type, param_name)?);
                }
                Ok(results)
            }
            _ => Self::convert_single(value, target_type, param_name),
        }
    }

    /// Converts a single (non-array) JSON value.
    fn convert_single(
        value: &Value,
        target_type: SearchParamType,
        param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        match target_type {
            SearchParamType::String => Self::convert_to_string(value, param_name),
            SearchParamType::Token => Self::convert_to_token(value, param_name),
            SearchParamType::Date => Self::convert_to_date(value, param_name),
            SearchParamType::Number => Self::convert_to_number(value, param_name),
            SearchParamType::Quantity => Self::convert_to_quantity(value, param_name),
            SearchParamType::Reference => Self::convert_to_reference(value, param_name),
            SearchParamType::Uri => Self::convert_to_uri(value, param_name),
            SearchParamType::Composite => {
                // Composite parameters are handled differently
                Ok(Vec::new())
            }
            SearchParamType::Special => {
                // Special parameters have custom handling
                Self::convert_special(value, param_name)
            }
        }
    }

    /// Converts a value to string type.
    ///
    /// Values are indexed **as written**, preserving case and accents. The
    /// case- and accent-insensitive comparisons that string search defaults to
    /// are done at query time — every backend either matches the folded
    /// companion value (`value_string_folded` / `search_params.string.folded`,
    /// written by the index writers via [`crate::search::fold_text`]) or applies
    /// a case-insensitive comparison to this raw value. Folding here instead
    /// would make `:exact` — which is defined as case- and accent-sensitive —
    /// impossible to answer, because the original spelling would be gone.
    fn convert_to_string(
        value: &Value,
        _param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        let mut results = Vec::new();

        match value {
            Value::String(s) => {
                results.push(IndexValue::string(s.as_str()));
            }
            Value::Object(obj) => {
                // HumanName
                if let Some(family) = obj.get("family").and_then(|v| v.as_str()) {
                    results.push(IndexValue::string(family));
                }
                if let Some(given) = obj.get("given").and_then(|v| v.as_array()) {
                    for g in given {
                        if let Some(s) = g.as_str() {
                            results.push(IndexValue::string(s));
                        }
                    }
                }
                if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
                    results.push(IndexValue::string(text));
                }

                // Address
                if let Some(line) = obj.get("line").and_then(|v| v.as_array()) {
                    for l in line {
                        if let Some(s) = l.as_str() {
                            results.push(IndexValue::string(s));
                        }
                    }
                }
                if let Some(city) = obj.get("city").and_then(|v| v.as_str()) {
                    results.push(IndexValue::string(city));
                }
                if let Some(state) = obj.get("state").and_then(|v| v.as_str()) {
                    results.push(IndexValue::string(state));
                }
                if let Some(postal) = obj.get("postalCode").and_then(|v| v.as_str()) {
                    results.push(IndexValue::string(postal));
                }
                if let Some(country) = obj.get("country").and_then(|v| v.as_str()) {
                    results.push(IndexValue::string(country));
                }
            }
            _ => {}
        }

        Ok(results)
    }

    /// Converts a value to token type.
    fn convert_to_token(
        value: &Value,
        _param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        let mut results = Vec::new();

        match value {
            Value::String(s) => {
                // Simple code: the system is implicit, not absent (#1379).
                // The extractor evaluates schema-less JSON, so a token
                // parameter on a `string`/`uri`/`id` element lands here too;
                // FHIR forbids the `system|` form for those.
                results.push(IndexValue::token_implicit_system(s.clone()));
            }
            Value::Bool(b) => {
                results.push(IndexValue::token_code(b.to_string()));
            }
            Value::Object(obj) => {
                // Coding (has code and optionally system/display)
                if obj.contains_key("code") && !obj.contains_key("coding") {
                    let system = obj.get("system").and_then(|v| v.as_str()).map(String::from);
                    let code = obj.get("code").and_then(|v| v.as_str()).unwrap_or_default();
                    let display = obj
                        .get("display")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    if !code.is_empty() {
                        results.push(IndexValue::token_with_display(system, code, display));
                    } else if let Some(system) = named_system(obj) {
                        // `"code": ""` reaches here only through the storage
                        // API: every REST write path drops empty strings
                        // (#2554). `[system]|` matches the Coding by its
                        // system alone (#2965).
                        results.push(IndexValue::token_with_display(Some(system), "", display));
                    } else if let Some(display) = named_display(obj) {
                        // Only a display: nothing for a code or system search
                        // to match, but `:text` searches `Coding.display`.
                        results.push(IndexValue::token_display_only(display));
                    }
                }

                // CodeableConcept (has coding array and optionally text)
                if let Some(coding) = obj.get("coding").and_then(|v| v.as_array()) {
                    let first_coding_row = results.len();
                    for c in coding {
                        let display = c.get("display").and_then(|v| v.as_str()).map(String::from);
                        if let Some(code) = c.get("code").and_then(|v| v.as_str()) {
                            let system = c.get("system").and_then(|v| v.as_str()).map(String::from);
                            results.push(IndexValue::token_with_display(system, code, display));
                        } else if let Some(system) = c.as_object().and_then(named_system) {
                            // A Coding with a system and no code matches
                            // `[system]|` (#2965).
                            results.push(IndexValue::token_with_display(Some(system), "", display));
                        } else if let Some(display) = c.as_object().and_then(named_display) {
                            // A Coding with only a display: `:text` searches
                            // `Coding.display` (search.html#token).
                            results.push(IndexValue::token_display_only(display));
                        }
                    }
                    // Also index CodeableConcept.text for :text modifier searches —
                    // but only when no coding row of this same concept can already
                    // carry it. See [`absorb_codeable_concept_text`].
                    if let Some(text) = obj.get("text").and_then(|v| v.as_str())
                        && !text.is_empty()
                        && !absorb_codeable_concept_text(&mut results[first_coding_row..], text)
                    {
                        results.push(IndexValue::token_display_only(text));
                    }
                }

                // Identifier (has a value or a system, may have type). A bare
                // Coding with a system and no `code` key and a ContactPoint
                // have the same shape and land here too.
                if (obj.contains_key("value") || obj.contains_key("system"))
                    && !obj.contains_key("code")
                    && !obj.contains_key("coding")
                {
                    let system = obj.get("system").and_then(|v| v.as_str()).map(String::from);
                    let value = obj
                        .get("value")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();

                    // Extract Identifier.type.coding for :of-type modifier
                    let (type_system, type_code) = obj
                        .get("type")
                        .and_then(|t| t.get("coding"))
                        .and_then(|c| c.as_array())
                        .and_then(|arr| arr.first())
                        .map(|coding| {
                            (
                                coding
                                    .get("system")
                                    .and_then(|v| v.as_str())
                                    .map(String::from),
                                coding
                                    .get("code")
                                    .and_then(|v| v.as_str())
                                    .map(String::from),
                            )
                        })
                        .unwrap_or((None, None));
                    // `:text` on an Identifier searches `Identifier.type.text`
                    // (search.html#token), so the row carries it as its
                    // display.
                    let type_text = obj
                        .get("type")
                        .and_then(|t| t.get("text"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from);

                    if system.as_deref().is_some_and(is_contact_point_system) {
                        // A ContactPoint: "the URI portion ([system]|) is not
                        // used (only the [code] portion)" (search.html#token),
                        // so its `system` (`phone`, `email`, ...) is not the
                        // row's system. The value is indexed like a `code`
                        // element: `value`, `|value` and `anything|value`
                        // match it, and `phone|` does not. One with no value
                        // has nothing to match and gets no row.
                        //
                        // The converter sees no datatype, so it goes by the
                        // system's value: an Identifier or Coding whose system
                        // is literally a ContactPointSystem code is indexed
                        // this way too. That is a valid string, but not the
                        // URL `Identifier.system` and `Coding.system` are
                        // defined as.
                        if !value.is_empty() {
                            results.push(IndexValue::token_implicit_system(value));
                        }
                    } else if !value.is_empty() {
                        results.push(IndexValue::Token {
                            system,
                            code: value.to_string(),
                            display: type_text,
                            identifier_type_system: type_system,
                            identifier_type_code: type_code,
                        });
                    } else if obj.get("value").is_none_or(|v| v.as_str() == Some(""))
                        && let Some(system) = named_system(obj)
                    {
                        // `[system]|` is "any element where the value of
                        // [system] matches the system property of the
                        // Identifier or Coding" (search.html#token), and
                        // `Identifier.value` and `Coding.code` are 0..1, so a
                        // system alone is enough to match (#2965). The row's
                        // code is empty: no `code`, `|code` or `system|code`
                        // form can match it. A non-string `value` is not an
                        // Identifier's.
                        results.push(IndexValue::Token {
                            system: Some(system),
                            code: String::new(),
                            display: named_display(obj).map(String::from).or(type_text),
                            identifier_type_system: type_system,
                            identifier_type_code: type_code,
                        });
                    }
                } else if !obj.contains_key("code")
                    && !obj.contains_key("coding")
                    && let Some(display) = named_display(obj)
                {
                    // A bare Coding with only a display (as in `meta.tag`):
                    // `:text` searches `Coding.display`.
                    results.push(IndexValue::token_display_only(display));
                }
            }
            _ => {}
        }

        Ok(results)
    }

    /// The single range a `Period` is indexed as, or `None` when it has
    /// neither bound.
    ///
    /// A bound that is present but not a date drops the whole `Period`, with
    /// a warning, as an unparseable point is dropped: reading it as open would
    /// make the `Period` match searches it has nothing to do with.
    fn period_range(
        period: &serde_json::Map<String, Value>,
        param_name: &str,
    ) -> Option<IndexValue> {
        let bound = |key: &str| period.get(key).and_then(Value::as_str);
        let (start, end) = (bound("start"), bound("end"));
        for raw in [start, end].into_iter().flatten() {
            if super::date_value::parse_stored_date(raw).is_none() {
                tracing::warn!(
                    param = param_name,
                    value = raw,
                    "skipping a Period in the search index: a bound is not a date"
                );
                return None;
            }
        }
        IndexValue::date_range(start, end)
    }

    /// Converts a value to date type.
    fn convert_to_date(
        value: &Value,
        param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        let mut results = Vec::new();

        match value {
            Value::String(s) => {
                // ISO date string
                results.push(IndexValue::date(s.clone()));
            }
            Value::Object(obj) => {
                // Period: one range, not its two ends as unrelated points
                // (#1391).
                results.extend(Self::period_range(obj, param_name));

                // Timing: only its `repeat.boundsPeriod` is indexed.
                if let Some(bounds_period) = obj
                    .get("repeat")
                    .and_then(|v| v.get("boundsPeriod"))
                    .and_then(|v| v.as_object())
                {
                    results.extend(Self::period_range(bounds_period, param_name));
                }
            }
            _ => {}
        }

        Ok(results)
    }

    /// Converts a value to number type.
    fn convert_to_number(
        value: &Value,
        param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        match value {
            Value::Number(n) => {
                let f = n
                    .as_f64()
                    .ok_or_else(|| ExtractionError::ConversionFailed {
                        param_name: param_name.to_string(),
                        expected_type: "number".to_string(),
                        actual_value: n.to_string(),
                    })?;
                Ok(vec![IndexValue::number(f)])
            }
            Value::String(s) => {
                let f: f64 = s.parse().map_err(|_| ExtractionError::ConversionFailed {
                    param_name: param_name.to_string(),
                    expected_type: "number".to_string(),
                    actual_value: s.clone(),
                })?;
                Ok(vec![IndexValue::number(f)])
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Converts a value to quantity type.
    fn convert_to_quantity(
        value: &Value,
        param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        let mut results = Vec::new();

        let Value::Object(obj) = value else {
            return Ok(results);
        };
        let text = |o: &serde_json::Map<String, Value>, k: &str| {
            o.get(k).and_then(|v| v.as_str()).map(String::from)
        };

        if let Some(val) = obj.get("value").and_then(|v| v.as_f64()) {
            let unit = text(obj, "unit");
            let system = text(obj, "system");
            let code = text(obj, "code");

            results.push(IndexValue::Quantity {
                value: val,
                unit: unit.or_else(|| code.clone()),
                system,
                code,
                high: QuantityHigh::Point,
            });
        } else if obj.contains_key("low") || obj.contains_key("high") {
            // A Range: the closed interval [low, high]; a missing bound is
            // open on that side (#2602).
            let low = obj.get("low").and_then(|v| v.as_object());
            let high = obj.get("high").and_then(|v| v.as_object());
            let low_v = low.and_then(|o| o.get("value")).and_then(|v| v.as_f64());
            let high_v = high.and_then(|o| o.get("value")).and_then(|v| v.as_f64());
            if low_v.is_none() && high_v.is_none() {
                return Ok(results);
            }
            if let (Some(l), Some(h)) = (low_v, high_v) {
                if l > h {
                    tracing::warn!(param = param_name, "Range with low > high is not indexed");
                    return Ok(results);
                }
            }
            // Unit identity comes from the bounds that carry a value.
            let ident = |o: Option<&serde_json::Map<String, Value>>| {
                o.map(|o| (text(o, "unit"), text(o, "system"), text(o, "code")))
            };
            let (l_id, h_id) = (
                if low_v.is_some() { ident(low) } else { None },
                if high_v.is_some() { ident(high) } else { None },
            );
            if let (Some(l), Some(h)) = (&l_id, &h_id) {
                if l.1 != h.1 || l.2 != h.2 {
                    tracing::warn!(
                        param = param_name,
                        "Range whose bounds use different units is not indexed"
                    );
                    return Ok(results);
                }
            }
            let (unit, system, code) = l_id.or(h_id).unwrap_or((None, None, None));
            results.push(IndexValue::Quantity {
                value: low_v.unwrap_or(super::range::QUANTITY_OPEN_LOW),
                unit: unit.or_else(|| code.clone()),
                system,
                code,
                high: match high_v {
                    Some(h) => QuantityHigh::At(h),
                    None => QuantityHigh::Open,
                },
            });
        }

        Ok(results)
    }

    /// Converts a value to reference type.
    fn convert_to_reference(
        value: &Value,
        _param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        let mut results = Vec::new();

        match value {
            Value::String(s) => {
                results.push(IndexValue::reference(s.clone()));
            }
            Value::Object(obj) => {
                if let Some(reference) = obj.get("reference").and_then(|v| v.as_str()) {
                    let display = obj
                        .get("display")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    results.push(IndexValue::reference_with_display(reference, display));
                }
            }
            _ => {}
        }

        Ok(results)
    }

    /// Converts a value to URI type.
    fn convert_to_uri(
        value: &Value,
        _param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        match value {
            Value::String(s) => Ok(vec![IndexValue::uri(s.clone())]),
            _ => Ok(Vec::new()),
        }
    }

    /// Handles special parameter types.
    fn convert_special(
        value: &Value,
        param_name: &str,
    ) -> Result<Vec<IndexValue>, ExtractionError> {
        // For now, treat special parameters like their base type
        match param_name {
            "_id" => {
                if let Value::String(s) = value {
                    Ok(vec![IndexValue::token_code(s.clone())])
                } else {
                    Ok(Vec::new())
                }
            }
            "_lastUpdated" => Self::convert_to_date(value, param_name),
            "_tag" | "_security" => Self::convert_to_token(value, param_name),
            "_profile" | "_source" => Self::convert_to_uri(value, param_name),
            _ => Ok(Vec::new()),
        }
    }
}

/// The `system` of a Coding or Identifier, when it names one: a non-empty
/// string (#2965).
fn named_system(obj: &serde_json::Map<String, Value>) -> Option<String> {
    obj.get("system")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The `display` of a Coding, when it has one: a non-empty string.
fn named_display(obj: &serde_json::Map<String, Value>) -> Option<&str> {
    obj.get("display")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

/// Whether `system` is a `ContactPoint.system` code (the required
/// ContactPointSystem value set, the same in R4, R4B and R5), so an object
/// with that system is taken for a ContactPoint rather than an Identifier or
/// Coding (#2965). An Identifier or Coding whose system is literally one of
/// these codes is taken for one too.
fn is_contact_point_system(system: &str) -> bool {
    matches!(
        system,
        "phone" | "fax" | "email" | "pager" | "url" | "sms" | "other"
    )
}

/// Places a `CodeableConcept.text` onto one of the concept's own coding rows,
/// returning `true` when it found a home and needs no `search_index` row of its
/// own.
///
/// `text` is indexed so that `:text` (and its `:code-text` / `:text-advanced`
/// relatives) can match the human-readable label. Every backend answers those
/// modifiers by matching the **display column of any row** for the parameter and
/// returning that row's `resource_id` — Postgres `value_token_display ILIKE`,
/// SQLite `value_token_display COLLATE NOCASE LIKE`, MongoDB `$regex` with `i`,
/// Elasticsearch `match` / `query_string` / `match_phrase_prefix` over the
/// analyzed `search_params.token.display`. None of them is sensitive to *which*
/// row of a resource carries the text, and none of them reads the code-less
/// row's other columns: its `value_token_code` is `""`, which no well-formed
/// token search names. So the text only has to appear in some row's display for
/// the same `(resource, param_name)`; a row of its own is pure duplication.
///
/// That duplication is the largest single multiplier in the Postgres index. In
/// the row census for run 33029355759, `Observation | code` holds 1,380,384 rows
/// for 689,080 resources — exactly 2.00 per resource, one LOINC coding plus one
/// code-less `text` row, because Synthea writes `code.text` as a verbatim copy of
/// `coding[0].display`. `Observation | category` and `| status`, which carry no
/// `text`, sit at exactly 1.00. The same doubling runs through `combo-code`
/// (1,996,340), `component-code` (615,956), `value-concept`, `combo-value-concept`
/// and every other CodeableConcept parameter — and it is *squared* inside the
/// composites, which cross the token axis with the value axis: `code-value-concept`
/// is 4.00 rows per complete instance where 1.00 would do.
///
/// Two dispositions, in order:
///
/// 1. A coding whose `display` already equals the text (ASCII-case-insensitively,
///    which every matcher above is) makes the row redundant outright. This is the
///    Synthea shape and the one that pays.
/// 2. Otherwise the text is parked on the first coding that has no `display` of
///    its own — the column is documented as "Coding.display or
///    CodeableConcept.text", so this is the value it was meant to hold, and no
///    display is overwritten.
///
/// Anything else (every coding has a *different* display) keeps its own row: the
/// text is not reachable through any existing row and dropping it would lose a
/// `:text` match. Non-ASCII case differences also keep the row, which errs toward
/// writing one row too many rather than losing a result.
fn absorb_codeable_concept_text(codings: &mut [IndexValue], text: &str) -> bool {
    let already_carried = codings.iter().any(|value| match value {
        IndexValue::Token {
            display: Some(display),
            ..
        } => display.eq_ignore_ascii_case(text),
        _ => false,
    });
    if already_carried {
        return true;
    }

    for value in codings.iter_mut() {
        if let IndexValue::Token { display, .. } = value
            && display.is_none()
        {
            *display = Some(text.to_string());
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_index_value_creation() {
        let s = IndexValue::string("test");
        assert_eq!(s.as_string(), Some("test"));
        assert_eq!(s.param_type(), SearchParamType::String);

        let t = IndexValue::token(Some("http://loinc.org".to_string()), "1234-5");
        assert_eq!(t.param_type(), SearchParamType::Token);

        let d = IndexValue::date("2024-01-15");
        if let IndexValue::Date { precision, .. } = d {
            assert_eq!(precision, DatePrecision::Day);
        }

        let r = IndexValue::reference("Patient/123");
        if let IndexValue::Reference {
            resource_type,
            resource_id,
            ..
        } = r
        {
            assert_eq!(resource_type, Some("Patient".to_string()));
            assert_eq!(resource_id, Some("123".to_string()));
        }
    }

    #[test]
    fn test_parse_reference() {
        let (rt, id) = parse_reference("Patient/123");
        assert_eq!(rt, Some("Patient".to_string()));
        assert_eq!(id, Some("123".to_string()));

        let (rt, id) = parse_reference("http://example.com/fhir/Patient/456");
        assert_eq!(rt, Some("Patient".to_string()));
        assert_eq!(id, Some("456".to_string()));
    }

    #[test]
    fn test_parse_reference_versioned_and_suffixes() {
        let p1 = (Some("Patient".to_string()), Some("p1".to_string()));
        for input in [
            "Patient/p1",
            "http://example.org/fhir/Patient/p1",
            "http://example.org/fhir/Patient/p1/_history/2",
            "Patient/p1/_history/3",
            "https://h/fhir/Patient/p1/_history/2?x=y",
            "http://h/fhir/Patient/p1#f",
            "Patient/p1?x=y",
        ] {
            assert_eq!(parse_reference(input), p1, "input: {input}");
        }
        for input in ["Patient", "a/b/c", "#p1", "", "Patient/", "/p1"] {
            assert_eq!(parse_reference(input), (None, None), "input: {input}");
        }
    }

    #[test]
    fn test_reference_keeps_raw_value_when_versioned() {
        match IndexValue::reference("Patient/p1/_history/3") {
            IndexValue::Reference {
                reference,
                resource_type,
                resource_id,
                ..
            } => {
                assert_eq!(reference, "Patient/p1/_history/3");
                assert_eq!(resource_type.as_deref(), Some("Patient"));
                assert_eq!(resource_id.as_deref(), Some("p1"));
            }
            other => panic!("expected reference, got {other:?}"),
        }
    }

    #[test]
    fn test_convert_string() {
        let value = json!("Smith");
        let results = ValueConverter::convert(&value, SearchParamType::String, "name").unwrap();
        assert_eq!(results.len(), 1);
        // Indexed as written: `:exact` needs the original spelling.
        assert_eq!(results[0].as_string(), Some("Smith"));
    }

    #[test]
    fn test_convert_human_name() {
        let value = json!({
            "family": "Smith",
            "given": ["John", "Jane"],
            "text": "John Jane Smith"
        });
        let results = ValueConverter::convert(&value, SearchParamType::String, "name").unwrap();

        let values: Vec<&str> = results.iter().filter_map(|v| v.as_string()).collect();
        assert_eq!(
            values,
            vec!["Smith", "John", "Jane", "John Jane Smith"],
            "family, each given, and the rendered text are all indexed"
        );
    }

    /// An `Address` indexes every string part, each as written — `address` is a
    /// string parameter that matches against any of them.
    #[test]
    fn test_convert_address() {
        let value = json!({
            "line": ["1 Long Street", "Apt 2"],
            "city": "Springfield",
            "state": "IL",
            "postalCode": "62704",
            "country": "USA"
        });
        let results = ValueConverter::convert(&value, SearchParamType::String, "address").unwrap();

        let values: Vec<&str> = results.iter().filter_map(|v| v.as_string()).collect();
        assert_eq!(
            values,
            vec![
                "1 Long Street",
                "Apt 2",
                "Springfield",
                "IL",
                "62704",
                "USA"
            ],
            "every address part is indexed, preserving case"
        );
    }

    #[test]
    fn test_convert_token_coding() {
        let value = json!({
            "system": "http://loinc.org",
            "code": "12345-6"
        });
        let results = ValueConverter::convert(&value, SearchParamType::Token, "code").unwrap();
        assert_eq!(results.len(), 1);

        if let IndexValue::Token { system, code, .. } = &results[0] {
            assert_eq!(system.as_ref().unwrap(), "http://loinc.org");
            assert_eq!(code, "12345-6");
        }
    }

    /// #1379: a `code` primitive's system is implicit, a system-less Coding's
    /// is absent. The index has to keep the two apart, or `system|code` either
    /// never matches the first or starts matching the second.
    #[test]
    fn test_convert_token_marks_code_primitives_only() {
        let systems = |value: Value| -> Vec<Option<String>> {
            ValueConverter::convert(&value, SearchParamType::Token, "p")
                .unwrap()
                .into_iter()
                .map(|v| match v {
                    IndexValue::Token { system, .. } => system,
                    other => panic!("expected a token, got {other:?}"),
                })
                .collect()
        };
        let implicit = Some(IMPLICIT_TOKEN_SYSTEM.to_string());

        assert_eq!(systems(json!("female")), vec![implicit]);
        // A Coding, bare or in a CodeableConcept, and an Identifier: absent.
        assert_eq!(systems(json!({"code": "1234-5"})), vec![None]);
        assert_eq!(systems(json!({"coding": [{"code": "1234-5"}]})), vec![None]);
        assert_eq!(systems(json!({"value": "mrn-1"})), vec![None]);
        // Booleans: FHIR forbids the `system|` form for them.
        assert_eq!(systems(json!(true)), vec![None]);
        // The marker is not a valid FHIR `uri`, so no real system collides.
        assert!(IMPLICIT_TOKEN_SYSTEM.contains(char::is_whitespace));
    }

    /// Returns the `display` of every token value, in order.
    fn displays(values: &[IndexValue]) -> Vec<Option<&str>> {
        values
            .iter()
            .map(|v| match v {
                IndexValue::Token { display, .. } => display.as_deref(),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_convert_codeable_concept() {
        let value = json!({
            "coding": [
                {"system": "http://snomed.info/sct", "code": "123"},
                {"system": "http://icd10.info", "code": "456"}
            ],
            "text": "Some condition"
        });
        let results = ValueConverter::convert(&value, SearchParamType::Token, "code").unwrap();
        // Two codings, neither with a display of its own, so the concept's text
        // rides on the first of them instead of claiming a third row.
        assert_eq!(results.len(), 2);
        assert_eq!(
            displays(&results),
            vec![Some("Some condition"), None],
            "`:text` still reaches the resource through the first coding"
        );
    }

    #[test]
    fn codeable_concept_text_equal_to_a_display_writes_no_extra_row() {
        // The Synthea shape, and the one that dominates the benchmark corpus:
        // `text` is a verbatim copy of `coding[0].display`.
        let value = json!({
            "coding": [{
                "system": "http://loinc.org",
                "code": "8302-2",
                "display": "Body Height"
            }],
            "text": "Body Height"
        });
        let results = ValueConverter::convert(&value, SearchParamType::Token, "code").unwrap();
        assert_eq!(results.len(), 1, "the text row would be a duplicate");
        assert_eq!(displays(&results), vec![Some("Body Height")]);
    }

    #[test]
    fn codeable_concept_text_matches_a_display_case_insensitively() {
        // Every `:text` matcher in the workspace is case-insensitive (ILIKE,
        // COLLATE NOCASE LIKE, $regex /i, a lowercasing analyzer), so a row that
        // differs only in case cannot change any result.
        let value = json!({
            "coding": [{"code": "123", "display": "BODY HEIGHT"}],
            "text": "Body Height"
        });
        let results = ValueConverter::convert(&value, SearchParamType::Token, "code").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(displays(&results), vec![Some("BODY HEIGHT")]);
    }

    #[test]
    fn codeable_concept_text_unlike_every_display_keeps_its_own_row() {
        // Dropping this one would lose a `:text` match: no existing row's
        // display contains "Raised blood pressure".
        let value = json!({
            "coding": [
                {"code": "123", "display": "Systolic BP"},
                {"code": "456", "display": "Diastolic BP"}
            ],
            "text": "Raised blood pressure"
        });
        let results = ValueConverter::convert(&value, SearchParamType::Token, "code").unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(
            displays(&results),
            vec![
                Some("Systolic BP"),
                Some("Diastolic BP"),
                Some("Raised blood pressure")
            ]
        );
        assert!(
            matches!(&results[2], IndexValue::Token { code, .. } if code.is_empty()),
            "the surviving text row is still the code-less display carrier"
        );
    }

    #[test]
    fn codeable_concept_text_without_any_coding_keeps_its_row() {
        // Nothing else carries it, and `code:missing=false` must stay true.
        let value = json!({ "coding": [], "text": "Free text only" });
        let results = ValueConverter::convert(&value, SearchParamType::Token, "code").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(displays(&results), vec![Some("Free text only")]);
    }

    #[test]
    fn codeable_concept_text_never_overwrites_a_display() {
        // Parking the text on a coding that already has a display would delete
        // that display from the index — a `:text` search for it would stop
        // matching. The first *display-less* coding takes it instead.
        let value = json!({
            "coding": [
                {"code": "123", "display": "Systolic BP"},
                {"code": "456"}
            ],
            "text": "Raised blood pressure"
        });
        let results = ValueConverter::convert(&value, SearchParamType::Token, "code").unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(
            displays(&results),
            vec![Some("Systolic BP"), Some("Raised blood pressure")]
        );
    }

    #[test]
    fn test_convert_identifier() {
        let value = json!({
            "system": "http://hospital.org/mrn",
            "value": "12345"
        });
        let results =
            ValueConverter::convert(&value, SearchParamType::Token, "identifier").unwrap();
        assert_eq!(results.len(), 1);

        if let IndexValue::Token { system, code, .. } = &results[0] {
            assert_eq!(system.as_ref().unwrap(), "http://hospital.org/mrn");
            assert_eq!(code, "12345");
        }
    }

    /// A token row as `(system, code, display, type system, type code)`.
    type TokenRow = (
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    /// The token rows `value` converts to.
    fn token_rows(value: Value) -> Vec<TokenRow> {
        ValueConverter::convert(&value, SearchParamType::Token, "identifier")
            .unwrap()
            .into_iter()
            .map(|v| match v {
                IndexValue::Token {
                    system,
                    code,
                    display,
                    identifier_type_system,
                    identifier_type_code,
                } => (
                    system,
                    code,
                    display,
                    identifier_type_system,
                    identifier_type_code,
                ),
                other => panic!("expected a token, got {other:?}"),
            })
            .collect()
    }

    /// The row of a system with an empty code and nothing else.
    fn system_row(system: &str) -> TokenRow {
        (Some(system.to_string()), String::new(), None, None, None)
    }

    /// #2965: `[system]|` matches an Identifier by its system alone, so one
    /// with a system and no value keeps a row, with an empty code.
    #[test]
    fn an_identifier_with_a_system_and_no_value_keeps_its_system() {
        const MRN: &str = "http://hospital.example/mrn";
        assert_eq!(token_rows(json!({"system": MRN})), vec![system_row(MRN)]);
        // `"value": ""` reaches the converter only through the storage API:
        // REST drops empty strings before indexing (#2554).
        assert_eq!(
            token_rows(json!({"system": MRN, "value": ""})),
            vec![system_row(MRN)]
        );
        assert_eq!(
            token_rows(json!({"use": "official", "system": MRN})),
            vec![system_row(MRN)]
        );
        // Its type still serves `:of-type`.
        assert_eq!(
            token_rows(json!({
                "type": {"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/v2-0203",
                    "code": "MR"
                }]},
                "system": MRN
            })),
            vec![(
                Some(MRN.to_string()),
                String::new(),
                None,
                Some("http://terminology.hl7.org/CodeSystem/v2-0203".to_string()),
                Some("MR".to_string()),
            )]
        );
        // The control: a value is indexed as before.
        assert_eq!(
            token_rows(json!({"system": MRN, "value": "123"})),
            vec![(Some(MRN.to_string()), "123".to_string(), None, None, None)]
        );
    }

    /// #2965: the same for a Coding with a system and no code, bare (as in
    /// `meta.tag`) or inside a CodeableConcept.
    #[test]
    fn a_coding_with_a_system_and_no_code_keeps_its_system() {
        const TAGS: &str = "http://example.org/tags";
        const LOINC: &str = "http://loinc.org";
        assert_eq!(token_rows(json!({"system": TAGS})), vec![system_row(TAGS)]);
        // `"code": ""` reaches the converter only through the storage API.
        assert_eq!(
            token_rows(json!({"system": TAGS, "code": ""})),
            vec![system_row(TAGS)]
        );
        assert_eq!(
            token_rows(json!({"system": TAGS, "code": "", "display": "Tag"})),
            vec![(
                Some(TAGS.to_string()),
                String::new(),
                Some("Tag".to_string()),
                None,
                None
            )]
        );
        assert_eq!(
            token_rows(json!({"coding": [{"system": LOINC}, {"system": LOINC, "code": "1234-5"}]})),
            vec![
                system_row(LOINC),
                (
                    Some(LOINC.to_string()),
                    "1234-5".to_string(),
                    None,
                    None,
                    None
                ),
            ]
        );
        // The concept's text rides on the code-less coding, as on any coding
        // without a display of its own.
        assert_eq!(
            token_rows(json!({"coding": [{"system": LOINC}], "text": "Heart rate"})),
            vec![(
                Some(LOINC.to_string()),
                String::new(),
                Some("Heart rate".to_string()),
                None,
                None
            )]
        );
    }

    /// #2965 changes nothing for an element with no system to match, nor for a
    /// ContactPoint, whose `system` is not a token's URI portion.
    #[test]
    fn no_system_row_without_a_named_system() {
        for value in [
            json!({"use": "official"}),
            json!({"system": ""}),
            json!({"system": "", "value": ""}),
            json!({"code": ""}),
            json!({"coding": [{"system": ""}]}),
            json!({"coding": [{"display": ""}]}),
            // Not an Identifier's value.
            json!({"system": "http://unitsofmeasure.org", "value": 5}),
            // ContactPoints without a value.
            json!({"system": "phone"}),
            json!({"system": "email", "use": "home"}),
            json!({"system": "url", "rank": 1}),
        ] {
            assert_eq!(token_rows(value.clone()), vec![], "{value}");
        }
    }

    /// A ContactPoint's `system` is not a token's URI portion
    /// (search.html#token: "the URI portion ([system]|) is not used"), so its
    /// value is indexed like a `code` element, once.
    #[test]
    fn a_contact_point_is_indexed_by_its_value_alone() {
        let implicit = |value: &str| {
            (
                Some(IMPLICIT_TOKEN_SYSTEM.to_string()),
                value.to_string(),
                None,
                None,
                None,
            )
        };
        for system in ["phone", "fax", "email", "pager", "url", "sms", "other"] {
            assert_eq!(
                token_rows(json!({"system": system, "value": "555-0100", "use": "home"})),
                vec![implicit("555-0100")],
                "{system}"
            );
        }
        // An Identifier's system is a URL and stays the row's system.
        assert_eq!(
            token_rows(json!({"system": "http://example.org/phone", "value": "555-0100"})),
            vec![(
                Some("http://example.org/phone".to_string()),
                "555-0100".to_string(),
                None,
                None,
                None
            )]
        );
    }

    /// `:text` on an Identifier searches `Identifier.type.text`
    /// (search.html#token), so the row carries it as its display.
    #[test]
    fn an_identifier_row_carries_its_type_text() {
        const MRN: &str = "http://hospital.example/mrn";
        const V2_0203: &str = "http://terminology.hl7.org/CodeSystem/v2-0203";
        let typed = |with_value: bool| {
            let mut identifier = json!({
                "type": {
                    "coding": [{"system": V2_0203, "code": "MR"}],
                    "text": "Medical record number"
                },
                "system": MRN
            });
            if with_value {
                identifier["value"] = json!("123");
            }
            identifier
        };
        for (identifier, code) in [(typed(true), "123"), (typed(false), "")] {
            assert_eq!(
                token_rows(identifier),
                vec![(
                    Some(MRN.to_string()),
                    code.to_string(),
                    Some("Medical record number".to_string()),
                    Some(V2_0203.to_string()),
                    Some("MR".to_string()),
                )]
            );
        }
        // No type text, no display.
        assert_eq!(
            token_rows(json!({"type": {"text": ""}, "system": MRN, "value": "123"})),
            vec![(Some(MRN.to_string()), "123".to_string(), None, None, None)]
        );
    }

    /// A Coding with only a display has no code or system to match, but
    /// `:text` searches `Coding.display`, so it keeps a display-only row.
    #[test]
    fn a_coding_with_only_a_display_keeps_a_text_row() {
        let text_row = |display: &str| (None, String::new(), Some(display.to_string()), None, None);
        // Inside a CodeableConcept, bare (as in `meta.tag`), and with the
        // empty code the storage API can pass.
        for value in [
            json!({"coding": [{"display": "Heart rate"}]}),
            json!({"display": "Heart rate"}),
            json!({"code": "", "display": "Heart rate"}),
        ] {
            assert_eq!(
                token_rows(value.clone()),
                vec![text_row("Heart rate")],
                "{value}"
            );
        }
        // The concept's text is already carried when it equals the display,
        // and keeps a row of its own when it differs.
        assert_eq!(
            token_rows(json!({"coding": [{"display": "Heart rate"}], "text": "heart rate"})),
            vec![text_row("Heart rate")]
        );
        assert_eq!(
            token_rows(json!({"coding": [{"display": "Heart rate"}], "text": "Pulse"})),
            vec![text_row("Heart rate"), text_row("Pulse")]
        );
    }

    #[test]
    fn test_convert_date() {
        let value = json!("2024-01-15T10:30:00Z");
        let results = ValueConverter::convert(&value, SearchParamType::Date, "date").unwrap();
        assert_eq!(results.len(), 1);

        if let IndexValue::Date {
            value,
            precision,
            end,
        } = &results[0]
        {
            assert!(value.starts_with("2024-01-15"));
            assert_eq!(*precision, DatePrecision::Second);
            assert_eq!(*end, DateEnd::Precision);
        }
    }

    /// #1316: the zone must not count towards the precision an indexed value
    /// carries. A negative offset used to index as millisecond.
    #[test]
    fn test_convert_date_precision_ignores_zone() {
        let precision_of = |value: Value| {
            let results = ValueConverter::convert(&value, SearchParamType::Date, "date").unwrap();
            results
                .iter()
                .map(|r| match r {
                    IndexValue::Date { precision, .. } => *precision,
                    other => panic!("expected a date, got {other:?}"),
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(
            precision_of(json!("2016-01-23T17:07:42-04:00")),
            vec![DatePrecision::Second]
        );
        assert_eq!(
            precision_of(json!("2016-01-23T17:07:42.123-04:00")),
            vec![DatePrecision::Millisecond]
        );
        // A Period is one row, at its start's precision.
        assert_eq!(
            precision_of(json!({
                "start": "2016-01-23T17:07:42-04:00",
                "end": "2016-01-24T17:07:42+05:30"
            })),
            vec![DatePrecision::Second]
        );
        // Not a valid dateTime, but still indexed, at the precision it shows.
        assert_eq!(
            precision_of(json!("2016-01-23T17:07-04:00")),
            vec![DatePrecision::Minute]
        );
    }

    /// An `instant` written to the second or finer is a point (#2962); a
    /// value too coarse to be an `instant` keeps the range it says.
    #[test]
    fn an_instant_value_is_a_point_from_the_second_down() {
        for (value, precision) in [
            ("2020-01-01T10:00:00Z", DatePrecision::Second),
            ("2020-01-01T10:00:00.000Z", DatePrecision::Millisecond),
            (
                "2020-01-01T10:00:00.123456+02:00",
                DatePrecision::Millisecond,
            ),
        ] {
            assert_eq!(
                IndexValue::instant(value),
                date_index(value, precision, DateEnd::Point),
                "{value}"
            );
        }
        for value in ["2020", "2020-01", "2020-01-01", "2020-01-01T10:00Z"] {
            assert_eq!(
                IndexValue::instant(value),
                IndexValue::date(value),
                "{value}"
            );
        }
        // Only a point's end changes: a Period and a non-date are untouched.
        let period = IndexValue::date_range(Some("2020-01-01T10:00:00Z"), None).unwrap();
        assert_eq!(period.clone().into_instant(), period);
        assert_eq!(
            IndexValue::string("x").into_instant(),
            IndexValue::string("x")
        );
    }

    fn date_index(start: &str, precision: DatePrecision, end: DateEnd) -> IndexValue {
        IndexValue::Date {
            value: start.to_string(),
            precision,
            end,
        }
    }

    /// #1391: a Period is one range, not its two ends as unrelated points.
    #[test]
    fn test_convert_period() {
        let value = json!({
            "start": "2024-01-01",
            "end": "2024-01-31"
        });
        let results = ValueConverter::convert(&value, SearchParamType::Date, "date").unwrap();
        assert_eq!(
            results,
            vec![date_index(
                "2024-01-01",
                DatePrecision::Day,
                DateEnd::At("2024-01-31".to_string())
            )]
        );
    }

    /// A missing side of a Period is open; a Period with neither side is not
    /// indexed at all.
    #[test]
    fn test_convert_open_period() {
        let convert =
            |value: Value| ValueConverter::convert(&value, SearchParamType::Date, "date").unwrap();

        assert_eq!(
            convert(json!({"start": "2024-01-01T10:00:00Z"})),
            vec![date_index(
                "2024-01-01T10:00:00Z",
                DatePrecision::Second,
                DateEnd::Open
            )]
        );
        assert_eq!(
            convert(json!({"end": "2024-06"})),
            vec![date_index(
                super::super::date_value::OPEN_START,
                DatePrecision::Month,
                DateEnd::At("2024-06".to_string())
            )]
        );
        assert!(convert(json!({})).is_empty());
    }

    /// A bound that is not a date drops the whole Period: reading it as open
    /// would over-match.
    #[test]
    fn test_convert_period_with_a_bad_bound_is_skipped() {
        for value in [
            json!({"start": "not-a-date", "end": "2024-03-15"}),
            json!({"start": "2024-03-15", "end": "2024-02-30"}),
        ] {
            let results = ValueConverter::convert(&value, SearchParamType::Date, "date").unwrap();
            assert!(results.is_empty(), "{value} should not be indexed");
        }
    }

    /// A Timing indexes its whole `repeat.boundsPeriod`, not just its start.
    #[test]
    fn test_convert_timing_bounds_period() {
        let value = json!({
            "event": ["2024-01-05"],
            "repeat": {
                "boundsPeriod": {"start": "2024-01-01", "end": "2024-03"},
                "frequency": 1,
                "period": 1,
                "periodUnit": "d"
            }
        });
        let results = ValueConverter::convert(&value, SearchParamType::Date, "date").unwrap();
        assert_eq!(
            results,
            vec![date_index(
                "2024-01-01",
                DatePrecision::Day,
                DateEnd::At("2024-03".to_string())
            )]
        );
    }

    fn quantity_rows(v: serde_json::Value) -> Vec<IndexValue> {
        ValueConverter::convert(&v, SearchParamType::Quantity, "onset-age").unwrap()
    }

    #[test]
    fn test_convert_range_is_a_closed_interval() {
        let rows = quantity_rows(json!({
            "low": {"value": 40, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a"},
            "high": {"value": 50, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a"}
        }));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].indexed_quantity_range(), Some((40.0, 50.0)));
        match &rows[0] {
            IndexValue::Quantity { unit, system, .. } => {
                assert_eq!(unit.as_deref(), Some("a"));
                assert_eq!(system.as_deref(), Some("http://unitsofmeasure.org"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn test_convert_open_ranges() {
        let low_only = quantity_rows(json!({"low": {"value": 60, "unit": "a"}}));
        assert_eq!(
            low_only[0].indexed_quantity_range(),
            Some((60.0, super::super::range::QUANTITY_OPEN_HIGH))
        );
        let high_only = quantity_rows(json!({"high": {"value": 10, "unit": "a"}}));
        assert_eq!(
            high_only[0].indexed_quantity_range(),
            Some((super::super::range::QUANTITY_OPEN_LOW, 10.0))
        );
        match &high_only[0] {
            IndexValue::Quantity { unit, .. } => assert_eq!(unit.as_deref(), Some("a")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn test_convert_range_without_bounds_or_inconsistent_is_skipped() {
        assert!(quantity_rows(json!({"low": {"unit": "a"}})).is_empty());
        assert!(
            quantity_rows(
                json!({"low": {"value": 5, "code": "a"}, "high": {"value": 1, "code": "a"}})
            )
            .is_empty()
        );
        assert!(
            quantity_rows(
                json!({"low": {"value": 1, "code": "a"}, "high": {"value": 2, "code": "mo"}})
            )
            .is_empty()
        );
    }

    #[test]
    fn test_quantity_is_a_point() {
        let rows = quantity_rows(json!({"value": 45, "unit": "a"}));
        assert_eq!(rows[0].indexed_quantity_range(), Some((45.0, 45.0)));
    }

    #[test]
    fn test_convert_quantity() {
        let value = json!({
            "value": 120.5,
            "unit": "mmHg",
            "system": "http://unitsofmeasure.org",
            "code": "mm[Hg]"
        });
        let results =
            ValueConverter::convert(&value, SearchParamType::Quantity, "value-quantity").unwrap();
        assert_eq!(results.len(), 1);

        if let IndexValue::Quantity {
            value,
            unit,
            system,
            code,
            ..
        } = &results[0]
        {
            assert!((value - 120.5).abs() < f64::EPSILON);
            assert_eq!(unit.as_ref().unwrap(), "mmHg");
            assert_eq!(system.as_ref().unwrap(), "http://unitsofmeasure.org");
            assert_eq!(code.as_ref().unwrap(), "mm[Hg]");
        }
    }

    #[test]
    fn test_convert_reference_object() {
        let value = json!({
            "reference": "Patient/123",
            "display": "John Smith"
        });
        let results =
            ValueConverter::convert(&value, SearchParamType::Reference, "subject").unwrap();
        assert_eq!(results.len(), 1);

        if let IndexValue::Reference {
            reference,
            resource_type,
            resource_id,
            display,
        } = &results[0]
        {
            assert_eq!(reference, "Patient/123");
            assert_eq!(resource_type.as_ref().unwrap(), "Patient");
            assert_eq!(resource_id.as_ref().unwrap(), "123");
            assert_eq!(display.as_ref().unwrap(), "John Smith");
        }
    }

    #[test]
    fn test_convert_array() {
        let value = json!(["one", "two", "three"]);
        let results = ValueConverter::convert(&value, SearchParamType::String, "name").unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn test_convert_codeable_concept_with_display() {
        // This is what would be extracted from Observation.code
        let value = json!({
            "coding": [
                {
                    "system": "http://loinc.org",
                    "code": "8867-4",
                    "display": "Heart rate"
                }
            ]
        });
        let results = ValueConverter::convert(&value, SearchParamType::Token, "code").unwrap();

        // Should have at least the coding entry
        assert!(!results.is_empty(), "Should have at least one result");

        // Find the token with code 8867-4
        let heart_rate = results
            .iter()
            .find(|v| matches!(v, IndexValue::Token { code, .. } if code == "8867-4"));
        assert!(heart_rate.is_some(), "Should have token with code 8867-4");

        // Verify display is populated
        if let Some(IndexValue::Token {
            system,
            code,
            display,
            ..
        }) = heart_rate
        {
            assert_eq!(system.as_ref().unwrap(), "http://loinc.org");
            assert_eq!(code, "8867-4");
            assert_eq!(
                display.as_ref().unwrap(),
                "Heart rate",
                "Display text should be populated"
            );
        }
    }

    #[test]
    fn test_convert_identifier_with_type() {
        // Identifier with type for :of-type modifier
        let value = json!({
            "type": {
                "coding": [
                    {
                        "system": "http://terminology.hl7.org/CodeSystem/v2-0203",
                        "code": "MR"
                    }
                ]
            },
            "system": "http://hospital.org/mrn",
            "value": "MRN12345"
        });
        let results =
            ValueConverter::convert(&value, SearchParamType::Token, "identifier").unwrap();

        assert_eq!(results.len(), 1);

        if let IndexValue::Token {
            system,
            code,
            identifier_type_system,
            identifier_type_code,
            ..
        } = &results[0]
        {
            assert_eq!(system.as_ref().unwrap(), "http://hospital.org/mrn");
            assert_eq!(code, "MRN12345");
            assert_eq!(
                identifier_type_system.as_ref().unwrap(),
                "http://terminology.hl7.org/CodeSystem/v2-0203",
                "Identifier type system should be populated"
            );
            assert_eq!(
                identifier_type_code.as_ref().unwrap(),
                "MR",
                "Identifier type code should be populated"
            );
        } else {
            panic!("Expected Token variant");
        }
    }
}
