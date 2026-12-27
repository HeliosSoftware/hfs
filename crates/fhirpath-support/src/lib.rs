//! # FHIRPath Support Types
//!
//! This crate provides the foundational types and traits that serve as a bridge between
//! the FHIRPath evaluator and the broader FHIR ecosystem. It defines the common data
//! structures and conversion interfaces that enable seamless integration across all
//! components of the FHIRPath implementation.
//!
//! ## Overview
//!
//! The fhirpath_support crate acts as the universal communication layer that allows:
//! - FHIRPath evaluator to work with unified result types
//! - FHIR data structures to convert into FHIRPath-compatible formats
//! - Code generation macros to produce FHIRPath-aware implementations
//! - Type conversion system to handle data transformation
//!
//! ## Core Types
//!
//! - [`EvaluationResult`] - Universal result type for FHIRPath expression evaluation
//! - [`EvaluationError`] - Comprehensive error handling for evaluation failures
//! - [`IntoEvaluationResult`] - Trait for converting types to evaluation results
//!
//! ## Usage Example
//!
//! ```rust
//! use helios_fhirpath_support::{EvaluationResult, IntoEvaluationResult};
//!
//! // Convert a string to an evaluation result
//! let text = "Hello, FHIR!".to_string();
//! let result = text.to_evaluation_result();
//! assert_eq!(result, EvaluationResult::String("Hello, FHIR!".to_string(), None, None));
//!
//! // Work with collections
//! let numbers = vec![1, 2, 3];
//! let collection = numbers.to_evaluation_result();
//! assert_eq!(collection.count(), 3);
//! ```

use rust_decimal::Decimal;
use rust_decimal::prelude::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

mod out_of_range_decimal;
mod type_info;
pub use out_of_range_decimal::OutOfRangeDecimal;
pub use type_info::{TypeInfo, TypeInfoResult};

/// Trait for FHIR choice element types.
///
/// This trait is implemented by generated enum types that represent FHIR choice elements
/// (fields with [x] in the FHIR specification). It provides metadata about the choice
/// element that enables proper polymorphic access in FHIRPath expressions.
///
/// # Example
///
/// For a FHIR field like `Observation.value[x]`, the generated enum would implement:
/// ```rust,ignore
/// impl ChoiceElement for ObservationValue {
///     fn base_name() -> &'static str {
///         "value"
///     }
///     
///     fn possible_field_names() -> Vec<&'static str> {
///         vec!["valueQuantity", "valueCodeableConcept", "valueString", ...]
///     }
/// }
/// ```
pub trait ChoiceElement {
    /// Returns the base name of the choice element without the [x] suffix.
    ///
    /// For example, for `value[x]`, this returns "value".
    fn base_name() -> &'static str;

    /// Returns all possible field names that this choice element can manifest as.
    ///
    /// For example, for `value[x]`, this might return:
    /// ["valueQuantity", "valueCodeableConcept", "valueString", ...]
    fn possible_field_names() -> Vec<&'static str>;
}

/// Trait for FHIR resource metadata.
///
/// This trait is implemented by generated FHIR resource structs to provide
/// metadata about the resource's structure, particularly which fields are
/// choice elements and which fields are included in summaries. This enables
/// accurate polymorphic field access in FHIRPath and proper `_summary` handling
/// in REST operations.
///
/// # Example
///
/// ```rust,ignore
/// impl FhirResourceMetadata for Observation {
///     fn choice_elements() -> &'static [&'static str] {
///         &["value", "effective", "component.value"]
///     }
///
///     fn summary_fields() -> &'static [&'static str] {
///         &["id", "meta", "status", "category", "code", "subject", "effective", "issued", "value"]
///     }
/// }
/// ```
pub trait FhirResourceMetadata {
    /// Returns the names of all choice element fields in this resource.
    ///
    /// The returned slice contains the base names (without [x]) of fields
    /// that are choice elements in the FHIR specification.
    fn choice_elements() -> &'static [&'static str];

    /// Returns the field names that should be included in resource summaries.
    ///
    /// These are fields marked with `isSummary: true` in the FHIR specification.
    /// The returned slice contains Rust field names (snake_case) for elements
    /// that should be included when `_summary=true` is requested — including
    /// raw identifiers (`r#type`, `r#use`, `r#abstract`, `r#for`) where the
    /// FHIR element name is a Rust keyword. Consumers that need the JSON
    /// element names should go through `helios_fhir::summary_elements` rather
    /// than convert these themselves (#1107).
    ///
    /// The default implementation returns an empty slice for backward compatibility
    /// with types that don't have summary metadata.
    fn summary_fields() -> &'static [&'static str] {
        &[]
    }
}

/// Universal conversion trait for transforming values into FHIRPath evaluation results.
///
/// This trait provides the bridge between FHIR data types and the FHIRPath evaluation
/// system. It allows any type to be converted into an `EvaluationResult` that can be
/// processed by FHIRPath expressions.
///
/// # Implementation Guidelines
///
/// When implementing this trait:
/// - Return `EvaluationResult::Empty` for `None` or missing values
/// - Use appropriate variant types (Boolean, String, Integer, etc.)
/// - For complex types, use `EvaluationResult::Object` with field mappings
/// - For arrays/collections, use `EvaluationResult::Collection`
///
/// # Examples
///
/// ```rust
/// use helios_fhirpath_support::{EvaluationResult, IntoEvaluationResult};
///
/// struct CustomType {
///     value: String,
///     active: bool,
/// }
///
/// impl IntoEvaluationResult for CustomType {
///     fn to_evaluation_result(&self) -> EvaluationResult {
///         let mut map = std::collections::HashMap::new();
///         map.insert("value".to_string(), self.value.to_evaluation_result());
///         map.insert("active".to_string(), self.active.to_evaluation_result());
///         EvaluationResult::Object { map, type_info: None }
///     }
/// }
/// ```
pub trait IntoEvaluationResult {
    /// Converts this value into a FHIRPath evaluation result.
    ///
    /// This method should transform the implementing type into the most appropriate
    /// `EvaluationResult` variant that represents the value's semantics in FHIRPath.
    fn to_evaluation_result(&self) -> EvaluationResult;
}

/// Stamps the FHIR type a choice element's key implies onto its evaluation result.
///
/// A choice element (`value[x]`) encodes its datatype in the JSON key — `valueString`,
/// `valueQuantity` — so the type is known from the variant alone and has to be attached
/// to the result for `.ofType()` to work. `String` results always take the key-derived
/// type; the other primitives keep a type the inner conversion already supplied.
///
/// This is shared out of the `FhirPath` derive rather than inlined per variant: choice
/// enums have one variant per permitted datatype, and repeating this match in each of
/// them across four FHIR versions is worth tens of megabytes of near-identical code in
/// any binary that links the models.
pub fn with_choice_type_info(result: EvaluationResult, fhir_type: &str) -> EvaluationResult {
    match result {
        EvaluationResult::String(s, _existing_type_info, m) => {
            // Always use the determined type from the field name for choice types
            EvaluationResult::String(s, Some(TypeInfoResult::new("FHIR", fhir_type)), m)
        }
        EvaluationResult::Integer(i, existing_type_info, m) => {
            let type_info =
                existing_type_info.unwrap_or_else(|| TypeInfoResult::new("FHIR", fhir_type));
            EvaluationResult::Integer(i, Some(type_info), m)
        }
        EvaluationResult::Decimal(d, existing_type_info, m) => {
            let type_info =
                existing_type_info.unwrap_or_else(|| TypeInfoResult::new("FHIR", fhir_type));
            EvaluationResult::Decimal(d, Some(type_info), m)
        }
        EvaluationResult::OutOfRangeDecimal(d, existing_type_info, m) => {
            let type_info =
                existing_type_info.unwrap_or_else(|| TypeInfoResult::new("FHIR", fhir_type));
            EvaluationResult::OutOfRangeDecimal(d, Some(type_info), m)
        }
        EvaluationResult::Boolean(b, existing_type_info, m) => {
            let type_info =
                existing_type_info.unwrap_or_else(|| TypeInfoResult::new("FHIR", fhir_type));
            EvaluationResult::Boolean(b, Some(type_info), m)
        }
        EvaluationResult::Object {
            map,
            type_info: existing_type_info,
        } => {
            let type_info =
                existing_type_info.unwrap_or_else(|| TypeInfoResult::new("FHIR", fhir_type));
            EvaluationResult::Object {
                map,
                type_info: Some(type_info),
            }
        }
        // For other types, return as-is
        other => other,
    }
}

/// Wraps a choice element's result in the single-key object FHIRPath expects.
///
/// The key is the type-suffixed field name (`valueString`), so navigation over the
/// parent resource sees the polymorphic field under its concrete name. The wrapper
/// object itself carries no type info.
///
/// Shared out of the `FhirPath` derive for the same reason as [`with_choice_type_info`].
pub fn wrap_choice_field(result: EvaluationResult, field_name: &str) -> EvaluationResult {
    let mut map = std::collections::HashMap::new();
    map.insert(field_name.to_string(), result);
    EvaluationResult::Object {
        map,
        type_info: None,
    }
}

/// Universal result type for FHIRPath expression evaluation.
///
/// This enum represents any value that can result from evaluating a FHIRPath expression
/// against FHIR data. It provides a unified type system that bridges FHIR's data model
/// with FHIRPath's evaluation semantics.
///
/// # Variants
///
/// - **`Empty`**: Represents no value or null (equivalent to FHIRPath's empty collection)
/// - **`Boolean`**: True/false values from boolean expressions
/// - **`String`**: Text values from FHIR strings, codes, URIs, etc.
/// - **`Decimal`**: High-precision decimal numbers for accurate numeric computation
/// - **`Integer`**: Whole numbers for counting and indexing operations
/// - **`Integer64`**: Explicit 64-bit integers for special cases
/// - **`Date`**: Date values in ISO format (YYYY-MM-DD)
/// - **`DateTime`**: DateTime values in ISO format with optional timezone
/// - **`Time`**: Time values in ISO format (HH:MM:SS)
/// - **`Quantity`**: Value with unit (e.g., "5.4 mg", "10 years")
/// - **`Collection`**: Ordered collections of evaluation results
/// - **`Object`**: Key-value structures representing complex FHIR types
///
/// # Type Safety
///
/// The enum is designed to prevent type errors at runtime by encoding FHIRPath's
/// type system at the Rust type level. Operations that require specific types
/// can pattern match on the appropriate variants.
///
/// # Examples
///
/// ```rust
/// use helios_fhirpath_support::EvaluationResult;
/// use rust_decimal::Decimal;
///
/// // Creating different result types
/// let empty = EvaluationResult::Empty;
/// let text = EvaluationResult::String("Patient".to_string(), None, None);
/// let number = EvaluationResult::Integer(42, None, None);
/// let number64 = EvaluationResult::Integer64(9223372036854775807, None, None); // max i64
/// let decimal = EvaluationResult::Decimal(Decimal::new(1234, 2), None, None); // 12.34
///
/// // Working with collections
/// let items = vec![text, number];
/// let collection = EvaluationResult::Collection {
///     items,
///     has_undefined_order: false,
///     type_info: None
/// };
///
/// assert_eq!(collection.count(), 2);
/// assert!(collection.is_collection());
/// ```
/// FHIR primitive metadata (id and extensions) carried alongside a primitive value.
///
/// In FHIR JSON, primitive values can have an associated metadata sibling field with
/// an underscore prefix, e.g. `{"birthDate": "1980-01-01", "_birthDate": {"id": "abc",
/// "extension": [...]}}`. This struct captures that metadata so FHIRPath expressions
/// like `Patient.active.id` and `Patient.birthDate.extension` can reach it.
///
/// `extension` holds each FHIR Extension as an `EvaluationResult::Object`.
///
/// `decimal_exponent` is not FHIR element metadata. It records the precision of a
/// FHIR decimal written with a positive exponent, which `rust_decimal::Decimal`
/// cannot hold (see the field docs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct PrimitiveElement {
    /// Optional element identifier (the `id` field of the Element).
    pub id: Option<String>,
    /// Extensions on the primitive, each represented as an `EvaluationResult::Object`.
    pub extension: Vec<EvaluationResult>,
    /// For a decimal whose least significant digit lies left of the units place,
    /// the power of ten of that digit. `9.5e2` is `Some(1)`: the value is `950`,
    /// but it is only precise to the tens. `rust_decimal` has no negative scale,
    /// so `Decimal::from_scientific("9.5e2")` is `950` at scale 0, the same as a
    /// literal `950`. `None` when the decimal's own scale already describes its
    /// precision. `lowBoundary()`/`highBoundary()` read it (#2173).
    pub decimal_exponent: Option<u32>,
}

impl PrimitiveElement {
    /// Returns true when there is no id, no extensions and no decimal precision hint.
    pub fn is_empty(&self) -> bool {
        self.id.is_none() && self.extension.is_empty() && self.decimal_exponent.is_none()
    }
}

#[derive(Debug, Clone)]
pub enum EvaluationResult {
    /// No value or empty collection.
    ///
    /// Represents the absence of a value, equivalent to FHIRPath's empty collection `{}`.
    /// This is the result when accessing non-existent properties or when filters
    /// match no elements.
    Empty,
    /// Boolean true/false value.
    ///
    /// Results from boolean expressions, existence checks, and logical operations.
    /// Also used for FHIR boolean fields. The trailing `Option<Box<PrimitiveElement>>`
    /// carries id/extension metadata when the source was a FHIR primitive with a
    /// `_field` sibling in JSON.
    Boolean(bool, Option<TypeInfoResult>, Option<Box<PrimitiveElement>>),
    /// Text string value.
    ///
    /// Used for FHIR string, code, uri, canonical, id, and other text-based types.
    /// Also results from string manipulation functions and conversions.
    String(
        String,
        Option<TypeInfoResult>,
        Option<Box<PrimitiveElement>>,
    ),
    /// High-precision decimal number.
    ///
    /// Uses `rust_decimal::Decimal` for precise arithmetic without floating-point
    /// errors. Required for FHIR's decimal type and mathematical operations.
    Decimal(
        Decimal,
        Option<TypeInfoResult>,
        Option<Box<PrimitiveElement>>,
    ),
    /// A decimal outside `rust_decimal`'s range, such as `1e999999999`.
    ///
    /// Held as significand digits and an exponent, never expanded. It has the
    /// Decimal type, but supports only ordering, equality, equivalence, `toString()`
    /// and negation; arithmetic, unit conversion and boundaries on it give empty
    /// (#2716). A FHIR Quantity whose `value` is out of range keeps this variant in
    /// its `value` field.
    OutOfRangeDecimal(
        OutOfRangeDecimal,
        Option<TypeInfoResult>,
        Option<Box<PrimitiveElement>>,
    ),
    /// Whole number value.
    ///
    /// Used for FHIR integer, positiveInt, unsignedInt types and counting operations.
    /// Also results from indexing and length functions.
    Integer(i64, Option<TypeInfoResult>, Option<Box<PrimitiveElement>>),
    /// 64-bit integer value.
    ///
    /// Explicit 64-bit integer type for cases where the distinction from regular
    /// integers is important.
    Integer64(i64, Option<TypeInfoResult>, Option<Box<PrimitiveElement>>),
    /// Date value in ISO format.
    ///
    /// Stores date as string in YYYY-MM-DD format. Handles FHIR date fields
    /// and results from date extraction functions.
    Date(
        String,
        Option<TypeInfoResult>,
        Option<Box<PrimitiveElement>>,
    ),
    /// DateTime value in ISO format.
    ///
    /// Stores datetime as string in ISO 8601 format with optional timezone.
    /// Handles FHIR dateTime and instant fields.
    DateTime(
        String,
        Option<TypeInfoResult>,
        Option<Box<PrimitiveElement>>,
    ),
    /// Time value in ISO format.
    ///
    /// Stores time as string in HH:MM:SS format. Handles FHIR time fields
    /// and results from time extraction functions.
    Time(
        String,
        Option<TypeInfoResult>,
        Option<Box<PrimitiveElement>>,
    ),
    /// Quantity with value and unit.
    ///
    /// Represents measurements with units (e.g., "5.4 mg", "10 years").
    /// First element is the numeric value, second is the unit string.
    /// Used for FHIR Quantity, Age, Duration, Distance, Count, and Money types.
    Quantity(
        Decimal,
        String,
        Option<TypeInfoResult>,
        Option<Box<PrimitiveElement>>,
    ),
    /// Ordered collection of evaluation results.
    ///
    /// Represents arrays, lists, and multi-valued FHIR elements. Collections
    /// maintain order for FHIRPath operations like indexing and iteration.
    ///
    /// # Fields
    ///
    /// - `items`: The ordered list of contained evaluation results
    /// - `has_undefined_order`: Flag indicating if the original source order
    ///   was undefined (affects certain FHIRPath operations)
    Collection {
        /// The ordered items in this collection
        items: Vec<EvaluationResult>,
        /// Whether the original source order was undefined
        has_undefined_order: bool,
        /// Optional type information
        type_info: Option<TypeInfoResult>,
    },
    /// Key-value object representing complex FHIR types.
    ///
    /// Used for FHIR resources, data types, and backbone elements. Keys are
    /// field names and values are the corresponding evaluation results.
    /// Enables property access via FHIRPath dot notation.
    ///
    /// The optional type_namespace and type_name fields preserve type information
    /// for the FHIRPath type() function.
    Object {
        /// The object's properties
        map: HashMap<String, EvaluationResult>,
        /// Optional type information
        type_info: Option<TypeInfoResult>,
    },
}

/// Comprehensive error type for FHIRPath evaluation failures.
///
/// This enum covers all categories of errors that can occur during FHIRPath expression
/// evaluation, from type mismatches to semantic violations. Each variant provides
/// specific context about the failure to aid in debugging and error reporting.
///
/// # Error Categories
///
/// - **Type Errors**: Mismatched types in operations or function calls
/// - **Argument Errors**: Invalid arguments passed to functions
/// - **Runtime Errors**: Errors during expression evaluation (division by zero, etc.)
/// - **Semantic Errors**: Violations of FHIRPath semantic rules
/// - **System Errors**: Internal errors and edge cases
///
/// # Error Handling
///
/// All variants implement `std::error::Error` and `Display` for standard Rust
/// error handling patterns. The error messages are designed to be user-friendly
/// and provide actionable information for debugging.
///
/// # Examples
///
/// ```rust
/// use helios_fhirpath_support::EvaluationError;
///
/// // Type error example
/// let error = EvaluationError::TypeError(
///     "Cannot add String and Integer".to_string()
/// );
///
/// // Display the error
/// println!("{}", error); // "Type Error: Cannot add String and Integer"
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EvaluationError {
    /// Type mismatch or incompatible type operation.
    ///
    /// Occurs when operations are attempted on incompatible types or when
    /// functions receive arguments of unexpected types.
    ///
    /// Example: "Expected Boolean, found Integer"
    TypeError(String),
    /// Invalid argument provided to a function.
    ///
    /// Occurs when function arguments don't meet the required constraints
    /// or format expectations.
    ///
    /// Example: "Invalid argument for function 'where'"
    InvalidArgument(String),
    /// Reference to an undefined variable.
    ///
    /// Occurs when expressions reference variables that haven't been defined
    /// in the current evaluation context.
    ///
    /// Example: "Variable '%undefinedVar' not found"
    UndefinedVariable(String),
    /// Invalid operation for the given operand types.
    ///
    /// Occurs when operators are used with incompatible operand types or
    /// when operations are not supported for the given types.
    ///
    /// Example: "Cannot add String and Integer"
    InvalidOperation(String),
    /// Incorrect number of arguments provided to a function.
    ///
    /// Occurs when functions are called with too many or too few arguments
    /// compared to their specification.
    ///
    /// Example: "Function 'substring' expects 1 or 2 arguments, got 3"
    InvalidArity(String),
    /// Invalid array or collection index.
    ///
    /// Occurs when collection indexing operations use invalid indices
    /// (negative numbers, non-integers, out of bounds).
    ///
    /// Example: "Index must be a non-negative integer"
    InvalidIndex(String),
    /// Attempted division by zero.
    ///
    /// Occurs during mathematical operations when the divisor is zero.
    /// This is a specific case of arithmetic error with clear semantics.
    DivisionByZero,
    /// Arithmetic operation resulted in overflow.
    ///
    /// Occurs when mathematical operations produce results that exceed
    /// the representable range of the target numeric type.
    ArithmeticOverflow,
    /// Invalid regular expression pattern.
    ///
    /// Occurs when regex-based functions receive malformed regex patterns
    /// that cannot be compiled.
    ///
    /// Example: "Invalid regex pattern: unclosed parenthesis"
    InvalidRegex(String),
    /// Invalid type specifier in type operations.
    ///
    /// Occurs when type checking operations (is, as, ofType) receive
    /// invalid or unrecognized type specifiers.
    ///
    /// Example: "Unknown type 'InvalidType'"
    InvalidTypeSpecifier(String),
    /// Collection cardinality error for singleton operations.
    ///
    /// Occurs when operations expecting a single value receive collections
    /// with zero or multiple items.
    ///
    /// Example: "Expected singleton, found collection with 3 items"
    SingletonEvaluationError(String),
    /// Semantic rule violation.
    ///
    /// Occurs when expressions violate FHIRPath semantic rules, such as
    /// accessing non-existent properties in strict mode or violating
    /// contextual constraints.
    ///
    /// Example: "Property 'invalidField' does not exist on type 'Patient'"
    SemanticError(String),
    /// Unsupported function called.
    ///
    /// Occurs when a FHIRPath function is recognized but not yet implemented
    /// in this evaluation engine.
    ///
    /// Example: "Function 'conformsTo' is not implemented"
    UnsupportedFunction(String),
    /// A terminology operation failed: no terminology server is configured, or a request to it
    /// failed (HTTP error, timeout, connection error, invalid response).
    ///
    /// Displays with the `Invalid Operation:` prefix these errors had before they got their own
    /// variant, so error text is unchanged.
    TerminologyError(String),
    /// The terminology call budget (`FHIRPATH_TERMINOLOGY_MAX_CALLS`) is used up. Also a
    /// terminology error: see [`EvaluationError::is_terminology_error`].
    TerminologyCallLimit(String),
    /// The evaluation was still running when the deadline its caller set for it had passed.
    ///
    /// Displays with the `Invalid Operation:` prefix, like the step limit of an evaluation.
    DeadlineExceeded(String),
    /// Generic error for cases not covered by specific variants.
    ///
    /// Used for internal errors, edge cases, or temporary error conditions
    /// that don't fit into the specific error categories.
    ///
    /// Example: "Internal evaluation error"
    Other(String),
}

// === Standard Error Trait Implementations ===

/// Implements the standard `Error` trait for `EvaluationError`.
///
/// This allows `EvaluationError` to be used with Rust's standard error handling
/// mechanisms, including `?` operator, `Result` combinators, and error chains.
impl std::error::Error for EvaluationError {}

/// Implements the `Display` trait for user-friendly error messages.
///
/// Provides formatted, human-readable error messages that include error category
/// prefixes for easy identification of error types.
impl std::fmt::Display for EvaluationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EvaluationError::TypeError(msg) => write!(f, "Type Error: {}", msg),
            EvaluationError::InvalidArgument(msg) => write!(f, "Invalid Argument: {}", msg),
            EvaluationError::UndefinedVariable(name) => write!(f, "Undefined Variable: {}", name),
            EvaluationError::InvalidOperation(msg) => write!(f, "Invalid Operation: {}", msg),
            EvaluationError::InvalidArity(msg) => write!(f, "Invalid Arity: {}", msg),
            EvaluationError::InvalidIndex(msg) => write!(f, "Invalid Index: {}", msg),
            EvaluationError::DivisionByZero => write!(f, "Division by zero"),
            EvaluationError::ArithmeticOverflow => write!(f, "Arithmetic overflow"),
            EvaluationError::InvalidRegex(msg) => write!(f, "Invalid Regex: {}", msg),
            EvaluationError::InvalidTypeSpecifier(msg) => {
                write!(f, "Invalid Type Specifier: {}", msg)
            }
            EvaluationError::SingletonEvaluationError(msg) => {
                write!(f, "Singleton Evaluation Error: {}", msg)
            }
            EvaluationError::SemanticError(msg) => write!(f, "Semantic Error: {}", msg),
            EvaluationError::UnsupportedFunction(msg) => write!(f, "Unsupported Function: {}", msg),
            EvaluationError::TerminologyError(msg)
            | EvaluationError::TerminologyCallLimit(msg)
            | EvaluationError::DeadlineExceeded(msg) => {
                write!(f, "Invalid Operation: {}", msg)
            }
            EvaluationError::Other(msg) => write!(f, "Evaluation Error: {}", msg),
        }
    }
}

impl EvaluationError {
    /// True for every failed terminology operation, including the call limit.
    pub fn is_terminology_error(&self) -> bool {
        matches!(
            self,
            Self::TerminologyError(_) | Self::TerminologyCallLimit(_)
        )
    }

    /// True when the terminology call budget (`FHIRPATH_TERMINOLOGY_MAX_CALLS`) is used up.
    pub fn is_terminology_call_limit(&self) -> bool {
        matches!(self, Self::TerminologyCallLimit(_))
    }

    /// True when the evaluation ran past the deadline its caller set for it.
    pub fn is_deadline_exceeded(&self) -> bool {
        matches!(self, Self::DeadlineExceeded(_))
    }
}

// === EvaluationResult Trait Implementations ===

/// Implements equality comparison for `EvaluationResult`.
///
/// This implementation follows FHIRPath equality semantics:
/// - Decimal values are normalized before comparison for precision consistency
/// - Collections compare both items and order flags
/// - Objects use HashMap equality (order-independent)
/// - Cross-variant comparisons always return `false`
///
/// # Examples
///
/// ```rust
/// use helios_fhirpath_support::EvaluationResult;
/// use rust_decimal::Decimal;
///
/// let a = EvaluationResult::String("test".to_string(), None, None);
/// let b = EvaluationResult::String("test".to_string(), None, None);
/// assert_eq!(a, b);
///
/// let c = EvaluationResult::Decimal(Decimal::new(100, 2), None, None); // 1.00
/// let d = EvaluationResult::Decimal(Decimal::new(1, 0), None, None);   // 1
/// assert_eq!(c, d); // Normalized decimals are equal
/// ```
impl PartialEq for EvaluationResult {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (EvaluationResult::Empty, EvaluationResult::Empty) => true,
            (EvaluationResult::Boolean(a, _, _), EvaluationResult::Boolean(b, _, _)) => a == b,
            (EvaluationResult::String(a, _, _), EvaluationResult::String(b, _, _)) => a == b,
            (EvaluationResult::Decimal(a, _, _), EvaluationResult::Decimal(b, _, _)) => {
                // Normalize decimals to handle precision differences (e.g., 1.0 == 1.00)
                a.normalize() == b.normalize()
            }
            (
                EvaluationResult::OutOfRangeDecimal(a, _, _),
                EvaluationResult::OutOfRangeDecimal(b, _, _),
            ) => a == b,
            (EvaluationResult::Integer(a, _, _), EvaluationResult::Integer(b, _, _)) => a == b,
            (EvaluationResult::Integer64(a, _, _), EvaluationResult::Integer64(b, _, _)) => a == b,
            (EvaluationResult::Date(a, _, _), EvaluationResult::Date(b, _, _)) => a == b,
            (EvaluationResult::DateTime(a, _, _), EvaluationResult::DateTime(b, _, _)) => a == b,
            (EvaluationResult::Time(a, _, _), EvaluationResult::Time(b, _, _)) => a == b,
            (
                EvaluationResult::Quantity(val_a, unit_a, _, _),
                EvaluationResult::Quantity(val_b, unit_b, _, _),
            ) => {
                // Quantities are equal if both value and unit match (normalized values)
                val_a.normalize() == val_b.normalize() && unit_a == unit_b
            }
            (
                EvaluationResult::Collection {
                    items: a_items,
                    has_undefined_order: a_undef,
                    ..
                },
                EvaluationResult::Collection {
                    items: b_items,
                    has_undefined_order: b_undef,
                    ..
                },
            ) => {
                // Collections are equal if both order flags and items match
                a_undef == b_undef && a_items == b_items
            }
            (EvaluationResult::Object { map: a, .. }, EvaluationResult::Object { map: b, .. }) => {
                a == b
            }
            _ => false,
        }
    }
}
/// Marker trait implementation indicating that `EvaluationResult` has total equality.
///
/// Since we implement `PartialEq` with total equality semantics (no NaN-like values),
/// we can safely implement `Eq`.
impl Eq for EvaluationResult {}

/// Implements partial ordering for `EvaluationResult`.
///
/// This provides a consistent ordering for sorting operations, but note that this
/// ordering is primarily for internal use (e.g., in collections) and may not
/// reflect FHIRPath's comparison semantics, which are handled separately.
impl PartialOrd for EvaluationResult {
    /// Compares two evaluation results for partial ordering.
    ///
    /// Since we implement total ordering, this always returns `Some`.
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Implements total ordering for `EvaluationResult`.
///
/// This provides a deterministic ordering for all evaluation results, enabling
/// their use in sorted collections. The ordering is defined by:
/// 1. Variant precedence (Empty < Boolean < Integer < ... < Object)
/// 2. Value comparison within the same variant
///
/// Note: This is an arbitrary but consistent ordering for internal use.
/// FHIRPath comparison operators use different semantics.
impl Ord for EvaluationResult {
    /// Compares two evaluation results for total ordering.
    ///
    /// Returns the ordering relationship between `self` and `other`.
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            // Order variants by type precedence
            (EvaluationResult::Empty, EvaluationResult::Empty) => Ordering::Equal,
            (EvaluationResult::Empty, _) => Ordering::Less,
            (_, EvaluationResult::Empty) => Ordering::Greater,

            (EvaluationResult::Boolean(a, _, _), EvaluationResult::Boolean(b, _, _)) => a.cmp(b),
            (EvaluationResult::Boolean(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::Boolean(_, _, _)) => Ordering::Greater,

            (EvaluationResult::Integer(a, _, _), EvaluationResult::Integer(b, _, _)) => a.cmp(b),
            (EvaluationResult::Integer(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::Integer(_, _, _)) => Ordering::Greater,

            (EvaluationResult::Integer64(a, _, _), EvaluationResult::Integer64(b, _, _)) => {
                a.cmp(b)
            }
            (EvaluationResult::Integer64(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::Integer64(_, _, _)) => Ordering::Greater,

            (EvaluationResult::Decimal(a, _, _), EvaluationResult::Decimal(b, _, _)) => a.cmp(b),
            (EvaluationResult::Decimal(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::Decimal(_, _, _)) => Ordering::Greater,

            (
                EvaluationResult::OutOfRangeDecimal(a, _, _),
                EvaluationResult::OutOfRangeDecimal(b, _, _),
            ) => a.cmp(b),
            (EvaluationResult::OutOfRangeDecimal(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::OutOfRangeDecimal(_, _, _)) => Ordering::Greater,

            (EvaluationResult::String(a, _, _), EvaluationResult::String(b, _, _)) => a.cmp(b),
            (EvaluationResult::String(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::String(_, _, _)) => Ordering::Greater,

            (EvaluationResult::Date(a, _, _), EvaluationResult::Date(b, _, _)) => a.cmp(b),
            (EvaluationResult::Date(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::Date(_, _, _)) => Ordering::Greater,

            (EvaluationResult::DateTime(a, _, _), EvaluationResult::DateTime(b, _, _)) => a.cmp(b),
            (EvaluationResult::DateTime(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::DateTime(_, _, _)) => Ordering::Greater,

            (EvaluationResult::Time(a, _, _), EvaluationResult::Time(b, _, _)) => a.cmp(b),
            (EvaluationResult::Time(_, _, _), _) => Ordering::Less,
            (_, EvaluationResult::Time(_, _, _)) => Ordering::Greater,

            (
                EvaluationResult::Quantity(val_a, unit_a, _, _),
                EvaluationResult::Quantity(val_b, unit_b, _, _),
            ) => {
                // Order by value first, then by unit string
                match val_a.cmp(val_b) {
                    Ordering::Equal => unit_a.cmp(unit_b),
                    other => other,
                }
            }
            (EvaluationResult::Quantity(_, _, _, _), _) => Ordering::Less,
            (_, EvaluationResult::Quantity(_, _, _, _)) => Ordering::Greater,

            (
                EvaluationResult::Collection {
                    items: a_items,
                    has_undefined_order: a_undef,
                    ..
                },
                EvaluationResult::Collection {
                    items: b_items,
                    has_undefined_order: b_undef,
                    ..
                },
            ) => {
                // Order by undefined_order flag first (false < true), then by items
                match a_undef.cmp(b_undef) {
                    Ordering::Equal => {
                        // Compare items as ordered lists (FHIRPath collections maintain order)
                        a_items.cmp(b_items)
                    }
                    other => other,
                }
            }
            (EvaluationResult::Collection { .. }, _) => Ordering::Less,
            (_, EvaluationResult::Collection { .. }) => Ordering::Greater,

            (EvaluationResult::Object { map: a, .. }, EvaluationResult::Object { map: b, .. }) => {
                // Compare objects by sorted keys, then by values
                let mut a_keys: Vec<_> = a.keys().collect();
                let mut b_keys: Vec<_> = b.keys().collect();
                a_keys.sort();
                b_keys.sort();

                match a_keys.cmp(&b_keys) {
                    Ordering::Equal => {
                        // Same keys: compare values in sorted key order
                        for key in a_keys {
                            match a[key].cmp(&b[key]) {
                                Ordering::Equal => continue,
                                non_equal => return non_equal,
                            }
                        }
                        Ordering::Equal
                    }
                    non_equal => non_equal,
                }
            } // Note: Object is the last variant, so no additional arms needed
        }
    }
}
/// Implements hashing for `EvaluationResult`.
///
/// This implementation enables use of `EvaluationResult` in hash-based collections
/// like `HashSet` and `HashMap`. The hash implementation is consistent with equality:
/// values that are equal will have the same hash.
///
/// # Hash Stability
///
/// - Decimal values are normalized before hashing for consistency
/// - Collections hash both the items and the order flag
/// - Objects hash keys in sorted order for deterministic results
/// - All variants include a discriminant hash to avoid collisions
///
/// # Use Cases
///
/// This implementation enables FHIRPath operations like:
/// - `distinct()` function using `HashSet` for deduplication
/// - `intersect()` and `union()` set operations
/// - Efficient lookups in evaluation contexts
impl Hash for EvaluationResult {
    /// Computes the hash of this evaluation result.
    ///
    /// The hash implementation ensures that equal values produce equal hashes
    /// and provides good distribution for hash-based collections.
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Hash the enum variant first to avoid cross-variant collisions
        core::mem::discriminant(self).hash(state);
        match self {
            // Empty has no additional data to hash
            EvaluationResult::Empty => {}
            EvaluationResult::Boolean(b, _, _) => b.hash(state),
            EvaluationResult::String(s, _, _) => s.hash(state),
            // Hash normalized decimal for consistency with equality
            EvaluationResult::Decimal(d, _, _) => d.normalize().hash(state),
            EvaluationResult::OutOfRangeDecimal(d, _, _) => d.hash(state),
            EvaluationResult::Integer(i, _, _) => i.hash(state),
            EvaluationResult::Integer64(i, _, _) => i.hash(state),
            EvaluationResult::Date(d, _, _) => d.hash(state),
            EvaluationResult::DateTime(dt, _, _) => dt.hash(state),
            EvaluationResult::Time(t, _, _) => t.hash(state),
            EvaluationResult::Quantity(val, unit, _, _) => {
                // Hash both normalized value and unit
                val.normalize().hash(state);
                unit.hash(state);
            }
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                // Hash order flag and items
                has_undefined_order.hash(state);
                items.len().hash(state);
                for item in items {
                    item.hash(state);
                }
            }
            EvaluationResult::Object { map, .. } => {
                // Hash objects with sorted keys for deterministic results
                // Note: We don't hash type_namespace/type_name to maintain compatibility
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                keys.len().hash(state);
                for key in keys {
                    key.hash(state);
                    map[key].hash(state);
                }
            }
        }
    }
}

// === EvaluationResult Methods ===

impl EvaluationResult {
    // === Constructor Methods ===

    /// Creates a Boolean result with System type.
    pub fn boolean(value: bool) -> Self {
        EvaluationResult::Boolean(value, Some(TypeInfoResult::new("System", "Boolean")), None)
    }

    /// Creates a Boolean result with FHIR type.
    pub fn fhir_boolean(value: bool) -> Self {
        EvaluationResult::Boolean(value, Some(TypeInfoResult::new("FHIR", "boolean")), None)
    }

    /// Creates a String result with System type.
    pub fn string(value: String) -> Self {
        EvaluationResult::String(value, Some(TypeInfoResult::new("System", "String")), None)
    }

    /// Creates a String result with FHIR type.
    pub fn fhir_string(value: String, fhir_type: &str) -> Self {
        EvaluationResult::String(value, Some(TypeInfoResult::new("FHIR", fhir_type)), None)
    }

    /// Creates an Integer result with System type.
    pub fn integer(value: i64) -> Self {
        EvaluationResult::Integer(value, Some(TypeInfoResult::new("System", "Integer")), None)
    }

    /// Creates an Integer result with FHIR type.
    pub fn fhir_integer(value: i64) -> Self {
        EvaluationResult::Integer(value, Some(TypeInfoResult::new("FHIR", "integer")), None)
    }

    /// Creates an Integer64 result with System type.
    pub fn integer64(value: i64) -> Self {
        EvaluationResult::Integer64(
            value,
            Some(TypeInfoResult::new("System", "Integer64")),
            None,
        )
    }

    /// Creates an Integer64 result with FHIR type.
    pub fn fhir_integer64(value: i64) -> Self {
        EvaluationResult::Integer64(value, Some(TypeInfoResult::new("FHIR", "integer64")), None)
    }

    /// Creates a Decimal result with System type.
    pub fn decimal(value: Decimal) -> Self {
        EvaluationResult::Decimal(value, Some(TypeInfoResult::new("System", "Decimal")), None)
    }

    /// Creates a Decimal result with FHIR type.
    pub fn fhir_decimal(value: Decimal) -> Self {
        EvaluationResult::Decimal(value, Some(TypeInfoResult::new("FHIR", "decimal")), None)
    }

    /// Creates a System Decimal result from decimal text, falling back to
    /// [`EvaluationResult::OutOfRangeDecimal`] when `rust_decimal` cannot hold it.
    /// Returns `None` when the text is not a decimal.
    pub fn decimal_from_text(text: &str) -> Option<Self> {
        let text = text.trim();
        let parsed = if text.contains(['e', 'E']) {
            Decimal::from_scientific(text).ok()
        } else {
            text.parse::<Decimal>().ok()
        };
        match parsed {
            Some(d) => Some(Self::decimal(d)),
            None => OutOfRangeDecimal::parse(text).map(|d| {
                EvaluationResult::OutOfRangeDecimal(
                    d,
                    Some(TypeInfoResult::new("System", "Decimal")),
                    None,
                )
            }),
        }
    }

    /// Creates an out-of-range Decimal result with FHIR type.
    pub fn fhir_out_of_range_decimal(value: OutOfRangeDecimal) -> Self {
        EvaluationResult::OutOfRangeDecimal(
            value,
            Some(TypeInfoResult::new("FHIR", "decimal")),
            None,
        )
    }

    /// Creates a Date result with System type.
    pub fn date(value: String) -> Self {
        EvaluationResult::Date(value, Some(TypeInfoResult::new("System", "Date")), None)
    }

    /// Creates a DateTime result with System type.
    pub fn datetime(value: String) -> Self {
        EvaluationResult::DateTime(value, Some(TypeInfoResult::new("System", "DateTime")), None)
    }

    /// Creates a Time result with System type.
    pub fn time(value: String) -> Self {
        EvaluationResult::Time(value, Some(TypeInfoResult::new("System", "Time")), None)
    }

    /// Creates a Quantity result with System type.
    pub fn quantity(value: Decimal, unit: String) -> Self {
        EvaluationResult::Quantity(
            value,
            unit,
            Some(TypeInfoResult::new("System", "Quantity")),
            None,
        )
    }

    /// Returns a reference to the primitive metadata (id/extension) if this is a primitive.
    pub fn primitive_element(&self) -> Option<&PrimitiveElement> {
        match self {
            EvaluationResult::Boolean(_, _, e)
            | EvaluationResult::String(_, _, e)
            | EvaluationResult::Decimal(_, _, e)
            | EvaluationResult::OutOfRangeDecimal(_, _, e)
            | EvaluationResult::Integer(_, _, e)
            | EvaluationResult::Integer64(_, _, e)
            | EvaluationResult::Date(_, _, e)
            | EvaluationResult::DateTime(_, _, e)
            | EvaluationResult::Time(_, _, e)
            | EvaluationResult::Quantity(_, _, _, e) => e.as_deref(),
            _ => None,
        }
    }

    /// Returns this primitive value with the given primitive metadata attached.
    /// Returns the value unchanged for non-primitive variants.
    pub fn with_primitive_element(self, element: PrimitiveElement) -> Self {
        if element.is_empty() {
            return self;
        }
        let boxed = Some(Box::new(element));
        match self {
            EvaluationResult::Boolean(v, t, _) => EvaluationResult::Boolean(v, t, boxed),
            EvaluationResult::String(v, t, _) => EvaluationResult::String(v, t, boxed),
            EvaluationResult::Decimal(v, t, _) => EvaluationResult::Decimal(v, t, boxed),
            EvaluationResult::OutOfRangeDecimal(v, t, _) => {
                EvaluationResult::OutOfRangeDecimal(v, t, boxed)
            }
            EvaluationResult::Integer(v, t, _) => EvaluationResult::Integer(v, t, boxed),
            EvaluationResult::Integer64(v, t, _) => EvaluationResult::Integer64(v, t, boxed),
            EvaluationResult::Date(v, t, _) => EvaluationResult::Date(v, t, boxed),
            EvaluationResult::DateTime(v, t, _) => EvaluationResult::DateTime(v, t, boxed),
            EvaluationResult::Time(v, t, _) => EvaluationResult::Time(v, t, boxed),
            EvaluationResult::Quantity(v, u, t, _) => EvaluationResult::Quantity(v, u, t, boxed),
            other => other,
        }
    }

    /// Creates a Collection result.
    pub fn collection(items: Vec<EvaluationResult>) -> Self {
        EvaluationResult::Collection {
            items,
            has_undefined_order: false,
            type_info: None,
        }
    }

    /// Creates an Object variant with just the map, no type information.
    pub fn object(map: HashMap<String, EvaluationResult>) -> Self {
        EvaluationResult::Object {
            map,
            type_info: None,
        }
    }

    /// Creates an Object variant with type information.
    pub fn typed_object(
        map: HashMap<String, EvaluationResult>,
        type_namespace: &str,
        type_name: &str,
    ) -> Self {
        EvaluationResult::Object {
            map,
            type_info: Some(TypeInfoResult::new(type_namespace, type_name)),
        }
    }

    /// Returns true when this is the Object representation of a FHIR primitive
    /// element that carries id/extension metadata but no value (e.g. a
    /// `_field` sibling holding only a data-absent-reason extension).
    ///
    /// Such an element is present in the tree (`exists()` is true) but has no
    /// system value, so value-consuming operations must treat it as empty
    /// input (see `hasValue()`/`getValue()` in the FHIR spec). The producers
    /// tag this case with type `FHIR.Element` (`Element<V, E>`) or
    /// `FHIR.decimal` (`DecimalElement<E>`); valued primitives are scalar
    /// variants, never Objects, and genuine complex types carry their own
    /// struct name, so those tags are unambiguous.
    pub fn is_valueless_primitive_element(&self) -> bool {
        match self {
            EvaluationResult::Object {
                type_info: Some(ti),
                ..
            } => ti.namespace == "FHIR" && (ti.name == "Element" || ti.name == "decimal"),
            _ => false,
        }
    }

    // === Value Extraction Methods ===

    /// Extracts the boolean value if this is a Boolean variant.
    pub fn as_boolean(&self) -> Option<bool> {
        match self {
            EvaluationResult::Boolean(val, _, _) => Some(*val),
            _ => None,
        }
    }

    /// Extracts the string value if this is a String variant.
    pub fn as_string(&self) -> Option<&String> {
        match self {
            EvaluationResult::String(val, _, _) => Some(val),
            _ => None,
        }
    }

    /// Extracts the integer value if this is an Integer variant.
    pub fn as_integer(&self) -> Option<i64> {
        match self {
            EvaluationResult::Integer(val, _, _) => Some(*val),
            _ => None,
        }
    }

    /// Extracts the integer value if this is an Integer64 variant.
    pub fn as_integer64(&self) -> Option<i64> {
        match self {
            EvaluationResult::Integer64(val, _, _) => Some(*val),
            _ => None,
        }
    }

    /// Extracts the decimal value if this is a Decimal variant.
    pub fn as_decimal(&self) -> Option<Decimal> {
        match self {
            EvaluationResult::Decimal(val, _, _) => Some(*val),
            _ => None,
        }
    }

    /// Extracts the date value if this is a Date variant.
    pub fn as_date(&self) -> Option<&String> {
        match self {
            EvaluationResult::Date(val, _, _) => Some(val),
            _ => None,
        }
    }

    /// Extracts the datetime value if this is a DateTime variant.
    pub fn as_datetime(&self) -> Option<&String> {
        match self {
            EvaluationResult::DateTime(val, _, _) => Some(val),
            _ => None,
        }
    }

    /// Extracts the time value if this is a Time variant.
    pub fn as_time(&self) -> Option<&String> {
        match self {
            EvaluationResult::Time(val, _, _) => Some(val),
            _ => None,
        }
    }

    /// Extracts the quantity value if this is a Quantity variant.
    pub fn as_quantity(&self) -> Option<(Decimal, &String)> {
        match self {
            EvaluationResult::Quantity(val, unit, _, _) => Some((*val, unit)),
            _ => None,
        }
    }
    /// Checks if this result represents a collection.
    ///
    /// Returns `true` only for the `Collection` variant, not for other
    /// multi-valued representations like `Object`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_fhirpath_support::EvaluationResult;
    ///
    /// let collection = EvaluationResult::Collection {
    ///     items: vec![],
    ///     has_undefined_order: false,
    ///     type_info: None,
    /// };
    /// assert!(collection.is_collection());
    ///
    /// let string = EvaluationResult::String("test".to_string(), None, None);
    /// assert!(!string.is_collection());
    /// ```
    pub fn is_collection(&self) -> bool {
        matches!(self, EvaluationResult::Collection { .. })
    }

    /// Returns the count of items according to FHIRPath counting rules.
    ///
    /// FHIRPath counting semantics:
    /// - `Empty`: 0 items
    /// - `Collection`: number of items in the collection
    /// - All other variants: 1 item (single values)
    ///
    /// This matches the behavior of FHIRPath's `count()` function.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_fhirpath_support::EvaluationResult;
    ///
    /// assert_eq!(EvaluationResult::Empty.count(), 0);
    /// assert_eq!(EvaluationResult::String("test".to_string(), None, None).count(), 1);
    ///
    /// let collection = EvaluationResult::Collection {
    ///     items: vec![
    ///         EvaluationResult::Integer(1, None, None),
    ///         EvaluationResult::Integer(2, None, None),
    ///     ],
    ///     has_undefined_order: false,
    ///     type_info: None,
    /// };
    /// assert_eq!(collection.count(), 2);
    /// ```
    pub fn count(&self) -> usize {
        match self {
            EvaluationResult::Empty => 0,
            EvaluationResult::Collection { items, .. } => items.len(),
            _ => 1, // All non-collection variants count as 1
        }
    }
    /// Converts the result to a boolean value according to FHIRPath truthiness rules.
    ///
    /// FHIRPath truthiness semantics:
    /// - `Empty`: `false`
    /// - `Boolean`: the boolean value itself
    /// - `String`: `false` if empty, `true` otherwise
    /// - `Decimal`/`Integer`: `false` if zero, `true` otherwise
    /// - `Quantity`: `false` if value is zero, `true` otherwise
    /// - `Collection`: `false` if empty, `true` otherwise
    /// - Other types: `true` (Date, DateTime, Time, Object)
    ///
    /// Note: This is different from boolean conversion for logical operators.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_fhirpath_support::EvaluationResult;
    /// use rust_decimal::Decimal;
    ///
    /// assert_eq!(EvaluationResult::Empty.to_boolean(), false);
    /// assert_eq!(EvaluationResult::Boolean(true, None, None).to_boolean(), true);
    /// assert_eq!(EvaluationResult::String("".to_string(), None, None).to_boolean(), false);
    /// assert_eq!(EvaluationResult::String("text".to_string(), None, None).to_boolean(), true);
    /// assert_eq!(EvaluationResult::Integer(0, None, None).to_boolean(), false);
    /// assert_eq!(EvaluationResult::Integer(42, None, None).to_boolean(), true);
    /// ```
    pub fn to_boolean(&self) -> bool {
        match self {
            EvaluationResult::Empty => false,
            EvaluationResult::Boolean(b, _, _) => *b,
            EvaluationResult::String(s, _, _) => !s.is_empty(),
            EvaluationResult::Decimal(d, _, _) => !d.is_zero(),
            EvaluationResult::OutOfRangeDecimal(d, _, _) => !d.is_zero(),
            EvaluationResult::Integer(i, _, _) => *i != 0,
            EvaluationResult::Integer64(i, _, _) => *i != 0,
            EvaluationResult::Quantity(q, _, _, _) => !q.is_zero(), // Truthy if value is non-zero
            EvaluationResult::Collection { items, .. } => !items.is_empty(),
            _ => true, // Date, DateTime, Time, Object are always truthy
        }
    }

    /// Converts the result to its string representation.
    ///
    /// This method provides the string representation used by FHIRPath's
    /// `toString()` function and string conversion operations.
    ///
    /// # Conversion Rules
    ///
    /// - `Empty`: empty string
    /// - `Boolean`: "true" or "false"
    /// - `String`: the string value itself
    /// - Numeric types: string representation of the number
    /// - Date/Time types: the ISO format string
    /// - `Quantity`: formatted as "value 'unit'"
    /// - `Collection`: if single item, its string value; otherwise bracketed list
    /// - `Object`: "\[object\]" placeholder
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_fhirpath_support::EvaluationResult;
    /// use rust_decimal::Decimal;
    ///
    /// assert_eq!(EvaluationResult::Empty.to_string_value(), "");
    /// assert_eq!(EvaluationResult::Boolean(true, None, None).to_string_value(), "true");
    /// assert_eq!(EvaluationResult::Integer(42, None, None).to_string_value(), "42");
    ///
    /// let quantity = EvaluationResult::Quantity(Decimal::new(54, 1), "mg".to_string(), None, None);
    /// assert_eq!(quantity.to_string_value(), "5.4 'mg'");
    /// ```
    pub fn to_string_value(&self) -> String {
        match self {
            EvaluationResult::Empty => "".to_string(),
            EvaluationResult::Boolean(b, _, _) => b.to_string(),
            EvaluationResult::String(s, _, _) => s.clone(),
            EvaluationResult::Decimal(d, _, _) => d.to_string(),
            EvaluationResult::OutOfRangeDecimal(d, _, _) => d.to_scientific_string(),
            EvaluationResult::Integer(i, _, _) => i.to_string(),
            EvaluationResult::Integer64(i, _, _) => i.to_string(),
            EvaluationResult::Date(d, _, _) => d.clone(), // Return stored string
            EvaluationResult::DateTime(dt, _, _) => dt.clone(), // Return stored string
            EvaluationResult::Time(t, _, _) => t.clone(), // Return stored string
            EvaluationResult::Quantity(val, unit, _, _) => {
                // Format as "value unit" for toString()
                // The FHIRPath spec for toString() doesn't require quotes around the unit
                let formatted_unit = format_unit_for_display(unit);
                format!("{} {}", val, formatted_unit)
            }
            EvaluationResult::Collection { items, .. } => {
                // FHIRPath toString rules for collections
                if items.len() == 1 {
                    // Single item: return its string value
                    items[0].to_string_value()
                } else {
                    // Multiple items: return bracketed comma-separated list
                    format!(
                        "[{}]",
                        items
                            .iter()
                            .map(|r| r.to_string_value())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            }
            EvaluationResult::Object { .. } => "[object]".to_string(),
        }
    }

    /// Converts the result to Boolean for logical operators (and, or, xor, implies).
    ///
    /// This method implements the specific boolean conversion rules used by FHIRPath
    /// logical operators, which are different from general truthiness rules.
    ///
    /// # Conversion Rules
    ///
    /// - `Boolean`: returns the boolean value unchanged
    /// - `String`: converts "true"/"t"/"yes"/"1"/"1.0" to `true`,
    ///   "false"/"f"/"no"/"0"/"0.0" to `false`, others to `Empty`
    /// - `Collection`: single items are recursively converted, empty becomes `Empty`,
    ///   multiple items cause an error
    /// - Other types: result in `Empty`
    ///
    /// # Errors
    ///
    /// Returns `SingletonEvaluationError` if called on a collection with multiple items.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_fhirpath_support::{EvaluationResult, EvaluationError};
    ///
    /// let true_str = EvaluationResult::String("true".to_string(), None, None);
    /// assert_eq!(true_str.to_boolean_for_logic().unwrap(), EvaluationResult::Boolean(true, None, None));
    ///
    /// let false_str = EvaluationResult::String("false".to_string(), None, None);
    /// assert_eq!(false_str.to_boolean_for_logic().unwrap(), EvaluationResult::Boolean(false, None, None));
    ///
    /// let other_str = EvaluationResult::String("maybe".to_string(), None, None);
    /// assert_eq!(other_str.to_boolean_for_logic().unwrap(), EvaluationResult::Empty);
    ///
    /// let integer = EvaluationResult::Integer(42, None, None);
    /// assert_eq!(integer.to_boolean_for_logic().unwrap(), EvaluationResult::Boolean(true, None, None));
    /// ```
    pub fn to_boolean_for_logic(&self) -> Result<EvaluationResult, EvaluationError> {
        // Default to R5 behavior for backward compatibility
        self.to_boolean_for_logic_with_r4_compat(false)
    }

    /// Converts this evaluation result to its boolean representation for logical operations
    /// with R4 compatibility mode for integer handling
    ///
    /// # Arguments
    /// * `r4_compat` - If true, uses R4 semantics where 0 is false and non-zero is true.
    ///   If false, uses R5+ semantics where all integers are truthy.
    pub fn to_boolean_for_logic_with_r4_compat(
        &self,
        r4_compat: bool,
    ) -> Result<EvaluationResult, EvaluationError> {
        match self {
            EvaluationResult::Boolean(b, type_info, _) => {
                Ok(EvaluationResult::Boolean(*b, type_info.clone(), None))
            }
            EvaluationResult::String(s, _, _) => {
                // Convert string to boolean based on recognized values
                Ok(match s.to_lowercase().as_str() {
                    "true" | "t" | "yes" | "1" | "1.0" => EvaluationResult::boolean(true),
                    "false" | "f" | "no" | "0" | "0.0" => EvaluationResult::boolean(false),
                    _ => EvaluationResult::Empty, // Unrecognized strings become Empty
                })
            }
            EvaluationResult::Collection { items, .. } => {
                match items.len() {
                    0 => Ok(EvaluationResult::Empty),
                    1 => items[0].to_boolean_for_logic_with_r4_compat(r4_compat), // Recursive conversion
                    n => Err(EvaluationError::SingletonEvaluationError(format!(
                        "Boolean logic requires singleton collection, found {} items",
                        n
                    ))),
                }
            }
            EvaluationResult::Integer(i, _, _) => {
                if r4_compat {
                    // R4/R4B: C-like semantics - 0 is false, non-zero is true
                    Ok(EvaluationResult::boolean(*i != 0))
                } else {
                    // R5/R6: All integers are truthy (even 0)
                    Ok(EvaluationResult::boolean(true))
                }
            }
            EvaluationResult::Integer64(i, _, _) => {
                if r4_compat {
                    // R4/R4B: C-like semantics - 0 is false, non-zero is true
                    Ok(EvaluationResult::boolean(*i != 0))
                } else {
                    // R5/R6: All integers are truthy (even 0)
                    Ok(EvaluationResult::boolean(true))
                }
            }
            // Per FHIRPath spec section 5.2: other types evaluate to Empty for logical operators
            EvaluationResult::Decimal(_, _, _)
            | EvaluationResult::OutOfRangeDecimal(_, _, _)
            | EvaluationResult::Date(_, _, _)
            | EvaluationResult::DateTime(_, _, _)
            | EvaluationResult::Time(_, _, _)
            | EvaluationResult::Quantity(_, _, _, _)
            | EvaluationResult::Object { .. } => Ok(EvaluationResult::Empty),
            EvaluationResult::Empty => Ok(EvaluationResult::Empty),
        }
    }

    /// Checks if the result is a String or Empty variant.
    ///
    /// This is a utility method used in various FHIRPath operations that
    /// need to distinguish string-like values from other types.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_fhirpath_support::EvaluationResult;
    ///
    /// assert!(EvaluationResult::Empty.is_string_or_empty());
    /// assert!(EvaluationResult::String("test".to_string(), None, None).is_string_or_empty());
    /// assert!(!EvaluationResult::Integer(42, None, None).is_string_or_empty());
    /// ```
    pub fn is_string_or_empty(&self) -> bool {
        matches!(
            self,
            EvaluationResult::String(_, _, _) | EvaluationResult::Empty
        )
    }

    /// Returns the type name of this evaluation result.
    ///
    /// This method returns a string representation of the variant type,
    /// useful for error messages, debugging, and type checking operations.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_fhirpath_support::EvaluationResult;
    ///
    /// assert_eq!(EvaluationResult::Empty.type_name(), "Empty");
    /// assert_eq!(EvaluationResult::String("test".to_string(), None, None).type_name(), "String");
    /// assert_eq!(EvaluationResult::Integer(42, None, None).type_name(), "Integer");
    ///
    /// let collection = EvaluationResult::Collection {
    ///     items: vec![],
    ///     has_undefined_order: false,
    ///     type_info: None,
    /// };
    /// assert_eq!(collection.type_name(), "Collection");
    /// ```
    pub fn type_name(&self) -> &'static str {
        match self {
            EvaluationResult::Empty => "Empty",
            EvaluationResult::Boolean(_, _, _) => "Boolean",
            EvaluationResult::String(_, _, _) => "String",
            EvaluationResult::Decimal(_, _, _) | EvaluationResult::OutOfRangeDecimal(_, _, _) => {
                "Decimal"
            }
            EvaluationResult::Integer(_, _, _) => "Integer",
            EvaluationResult::Integer64(_, _, _) => "Integer64",
            EvaluationResult::Date(_, _, _) => "Date",
            EvaluationResult::DateTime(_, _, _) => "DateTime",
            EvaluationResult::Time(_, _, _) => "Time",
            EvaluationResult::Quantity(_, _, _, _) => "Quantity",
            EvaluationResult::Collection { .. } => "Collection",
            EvaluationResult::Object { .. } => "Object",
        }
    }
}

// === IntoEvaluationResult Implementations ===
//
// The following implementations provide conversions from standard Rust types
// and common patterns into EvaluationResult variants. These enable seamless
// integration between Rust code and the FHIRPath evaluation system.

/// Converts a `String` to `EvaluationResult::String`.
///
/// This is the most direct conversion for text values in the FHIRPath system.
impl IntoEvaluationResult for String {
    fn to_evaluation_result(&self) -> EvaluationResult {
        EvaluationResult::string(self.clone())
    }
}

/// Converts a `bool` to `EvaluationResult::Boolean`.
///
/// Enables direct use of Rust boolean values in FHIRPath expressions.
impl IntoEvaluationResult for bool {
    fn to_evaluation_result(&self) -> EvaluationResult {
        EvaluationResult::boolean(*self)
    }
}

/// Converts an `i32` to `EvaluationResult::Integer`.
///
/// Automatically promotes to `i64` for consistent integer handling.
impl IntoEvaluationResult for i32 {
    fn to_evaluation_result(&self) -> EvaluationResult {
        EvaluationResult::integer(*self as i64)
    }
}

/// Converts an `i64` to `EvaluationResult::Integer`.
///
/// This is the primary integer type used in FHIRPath evaluation.
impl IntoEvaluationResult for i64 {
    fn to_evaluation_result(&self) -> EvaluationResult {
        EvaluationResult::integer64(*self)
    }
}

/// Converts an `f64` to `EvaluationResult::Decimal` with error handling.
///
/// Uses high-precision `Decimal` type to avoid floating-point errors.
/// Returns `Empty` for invalid values like NaN or Infinity.
impl IntoEvaluationResult for f64 {
    fn to_evaluation_result(&self) -> EvaluationResult {
        Decimal::from_f64(*self)
            .map(EvaluationResult::decimal)
            .unwrap_or(EvaluationResult::Empty)
    }
}

/// Converts a `rust_decimal::Decimal` to `EvaluationResult::Decimal`.
///
/// This is the preferred conversion for precise decimal values in FHIR.
impl IntoEvaluationResult for Decimal {
    fn to_evaluation_result(&self) -> EvaluationResult {
        EvaluationResult::decimal(*self)
    }
}

// === Generic Container Implementations ===
//
// These implementations handle common Rust container types, enabling
// seamless conversion of complex data structures to FHIRPath results.

/// Converts `Option<T>` to either the inner value's result or `Empty`.
///
/// This is fundamental for handling FHIR's optional fields and nullable values.
/// `Some(value)` converts the inner value, `None` becomes `Empty`.
impl<T> IntoEvaluationResult for Option<T>
where
    T: IntoEvaluationResult,
{
    fn to_evaluation_result(&self) -> EvaluationResult {
        match self {
            Some(value) => value.to_evaluation_result(),
            None => EvaluationResult::Empty,
        }
    }
}

/// Converts `Vec<T>` to `EvaluationResult::Collection`.
///
/// Each item in the vector is converted to an `EvaluationResult`. The resulting
/// collection is marked as having defined order (FHIRPath collections maintain order).
impl<T> IntoEvaluationResult for Vec<T>
where
    T: IntoEvaluationResult,
{
    fn to_evaluation_result(&self) -> EvaluationResult {
        let collection: Vec<EvaluationResult> = self
            .iter()
            .map(|item| item.to_evaluation_result())
            .collect();
        EvaluationResult::Collection {
            items: collection,
            has_undefined_order: false,
            type_info: None,
        }
    }
}

/// Converts `Box<T>` to the result of the boxed value.
///
/// This enables use of boxed values (often used to break circular references
/// in FHIR data structures) directly in FHIRPath evaluation.
impl<T> IntoEvaluationResult for Box<T>
where
    T: IntoEvaluationResult + ?Sized,
{
    fn to_evaluation_result(&self) -> EvaluationResult {
        (**self).to_evaluation_result()
    }
}

/// Convenience function for converting values to evaluation results.
///
/// This function provides a unified interface for conversion that can be used
/// by the evaluator and macro systems. It's particularly useful when working
/// with trait objects or in generic contexts.
///
/// # Arguments
///
/// * `value` - Any value implementing `IntoEvaluationResult`
///
/// # Returns
///
/// The `EvaluationResult` representation of the input value.
///
/// # Examples
///
/// ```rust
/// use helios_fhirpath_support::{convert_value_to_evaluation_result, EvaluationResult};
///
/// let result = convert_value_to_evaluation_result(&"hello".to_string());
/// assert_eq!(result, EvaluationResult::String("hello".to_string(), None, None));
///
/// let numbers = vec![1, 2, 3];
/// let collection_result = convert_value_to_evaluation_result(&numbers);
/// assert_eq!(collection_result.count(), 3);
/// ```
pub fn convert_value_to_evaluation_result<T>(value: &T) -> EvaluationResult
where
    T: IntoEvaluationResult + ?Sized,
{
    value.to_evaluation_result()
}

/// Formats a unit for display in toString() output
pub fn format_unit_for_display(unit: &str) -> String {
    // FHIRPath spec formatting for units in toString():
    // - Calendar word units (week, day, etc.): displayed without quotes
    // - UCUM code units ('wk', 'mg', etc.): displayed with quotes

    // Calendar word units that don't need quotes
    const CALENDAR_WORDS: &[&str] = &[
        "year",
        "years",
        "month",
        "months",
        "week",
        "weeks",
        "day",
        "days",
        "hour",
        "hours",
        "minute",
        "minutes",
        "second",
        "seconds",
        "millisecond",
        "milliseconds",
    ];

    if CALENDAR_WORDS.contains(&unit) {
        // Calendar word units: display without quotes (R5 behavior, likely correct)
        unit.to_string()
    } else {
        // UCUM code units: display with quotes
        format!("'{}'", unit)
    }
}

#[cfg(test)]
mod evaluation_error_tests {
    use super::EvaluationError;

    #[test]
    fn terminology_variants_display_and_classify() {
        let t = EvaluationError::TerminologyError("x".into());
        let c = EvaluationError::TerminologyCallLimit("x".into());
        assert_eq!(t.to_string(), "Invalid Operation: x");
        assert_eq!(c.to_string(), "Invalid Operation: x");
        assert!(t.is_terminology_error() && !t.is_terminology_call_limit());
        assert!(c.is_terminology_error() && c.is_terminology_call_limit());
        let o = EvaluationError::InvalidOperation("x".into());
        assert!(!o.is_terminology_error() && !o.is_terminology_call_limit());
    }

    #[test]
    fn the_deadline_variant_displays_and_classifies() {
        let d = EvaluationError::DeadlineExceeded("x".into());
        assert_eq!(d.to_string(), "Invalid Operation: x");
        assert!(d.is_deadline_exceeded() && !d.is_terminology_error());
        assert!(!EvaluationError::InvalidOperation("x".into()).is_deadline_exceeded());
    }
}
