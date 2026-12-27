//! What a `$validate-code` request gives to validate, read as the client
//! sent it.
//!
//! A `Coding` or a `CodeableConcept` that was supplied but cannot be validated
//! (no `system`, no `code`, no coding at all) is a validation outcome
//! (`result = false` with an issue that says why), not a request error: only
//! a request that supplies nothing to validate is refused. The same holds for
//! `CodeSystem/$validate-code`, `ValueSet/$validate-code` and the entries of
//! `$batch-validate-code`, which run the same code.
//!
//! The version parameters of the tx-ecosystem IG (`system-version`,
//! `force-system-version`, `check-system-version`) are checked here too:
//! naming two different versions of one code system as its default, or as
//! its override, is the client's error.

use std::collections::HashMap;

use serde_json::Value;

use super::params::collect_canonical_params;
use crate::error::HtsError;
use crate::types::ValidationIssue;

/// One coding of the request: the `coding` parameter, or an entry of
/// `codeableConcept.coding`. An empty string counts as absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CodingInput {
    /// Position in `CodeableConcept.coding`; `0` for the `coding` parameter.
    pub index: usize,
    pub system: Option<String>,
    pub code: Option<String>,
    pub display: Option<String>,
    pub version: Option<String>,
}

/// Why a coding cannot be validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub(super) enum CodingProblem {
    NoSystem,
    NoCode,
    NoSystemOrCode,
}

impl CodingInput {
    pub fn read(index: usize, coding: &Value) -> Self {
        let text = |name: &str| {
            coding
                .get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self {
            index,
            system: text("system"),
            code: text("code"),
            display: text("display"),
            version: text("version"),
        }
    }

    pub fn problem(&self) -> Option<CodingProblem> {
        match (&self.system, &self.code) {
            (Some(_), Some(_)) => None,
            (None, Some(_)) => Some(CodingProblem::NoSystem),
            (Some(_), None) => Some(CodingProblem::NoCode),
            (None, None) => Some(CodingProblem::NoSystemOrCode),
        }
    }

    /// `(system, code)` when the coding has both.
    pub fn pair(&self) -> Option<(&str, &str)> {
        Some((self.system.as_deref()?, self.code.as_deref()?))
    }
}

/// The codings of a CodeableConcept, in the order given. `coding` may be an
/// array (FHIR) or a single object (some tooling); anything else is no coding.
pub(super) fn codeable_concept_codings(cc: &Value) -> Vec<CodingInput> {
    match cc.get("coding") {
        Some(Value::Array(entries)) => entries
            .iter()
            .enumerate()
            .map(|(index, coding)| CodingInput::read(index, coding))
            .collect(),
        Some(coding @ Value::Object(_)) => vec![CodingInput::read(0, coding)],
        _ => Vec::new(),
    }
}

/// The path of coding `index` of a CodeableConcept.
pub(super) fn cc_coding_path(index: usize) -> String {
    format!("CodeableConcept.coding[{index}]")
}

/// The issue for a coding that cannot be validated, reported on the coding
/// itself (`path`). It is a warning: only the caller knows whether a coding
/// with no system or no code is acceptable where it came from. The coding
/// does not validate all the same.
pub(super) fn problem_issue(problem: CodingProblem, path: &str) -> ValidationIssue {
    let (text, message_id) = match problem {
        CodingProblem::NoSystem => (
            "Coding has no system. A code with no system has no defined meaning, \
             and it cannot be validated. A system should be provided",
            "Coding_has_no_system__cannot_validate",
        ),
        CodingProblem::NoCode => (
            "Coding has no code, so there is nothing to validate. A code should be provided",
            "Coding_has_no_code__cannot_validate",
        ),
        CodingProblem::NoSystemOrCode => (
            "Coding has no system or code, so there is nothing to validate. \
             A system and a code should be provided",
            "Coding_has_no_system_or_code__cannot_validate",
        ),
    };
    ValidationIssue {
        severity: "warning".into(),
        fhir_code: "invalid".into(),
        tx_code: "invalid-data".into(),
        text: text.into(),
        expression: Some(path.to_string()),
        location: Some(path.to_string()),
        message_id: Some(message_id.into()),
    }
}

/// Whether `issue` is one of [`problem_issue`].
pub(super) fn is_problem_issue(issue: &ValidationIssue) -> bool {
    matches!(
        issue.message_id.as_deref(),
        Some(
            "Coding_has_no_system__cannot_validate"
                | "Coding_has_no_code__cannot_validate"
                | "Coding_has_no_system_or_code__cannot_validate"
        )
    )
}

/// Refuse a request that names two different versions of one code system in
/// `system-version` (its default) or in `force-system-version` (its
/// override): the server cannot tell which one is meant. The same version
/// given twice is the same as giving it once.
///
/// ## Errors
///
/// Returns [`HtsError::VersionError`] (HTTP 400).
pub(crate) fn ensure_version_params_agree(params: &[Value]) -> Result<(), HtsError> {
    for (name, message_id, role) in [
        (
            "system-version",
            "SYSTEM_VERSION_MULTIPLE_DEFAULT",
            "default",
        ),
        (
            "force-system-version",
            "SYSTEM_VERSION_MULTIPLE_OVERRIDE",
            "override",
        ),
    ] {
        let pins = collect_canonical_params(params, name);
        if pins.len() < 2 {
            continue;
        }
        let mut seen: HashMap<&str, &str> = HashMap::with_capacity(pins.len());
        for (system, version) in &pins {
            match seen.get(system.as_str()) {
                Some(first) if *first != version.as_str() => {
                    return Err(HtsError::VersionError {
                        message_id,
                        message: format!(
                            "The code system '{system}' has more than one {role} version \
                             ('{first}' and '{version}') in the {name} parameters"
                        ),
                    });
                }
                Some(_) => {}
                None => {
                    seen.insert(system, version);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_coding_is_read_with_empty_strings_as_absent() {
        let coding = CodingInput::read(2, &json!({"system": "", "code": "a", "display": "A"}));
        assert_eq!(coding.index, 2);
        assert_eq!(coding.system, None);
        assert_eq!(coding.problem(), Some(CodingProblem::NoSystem));
        assert_eq!(coding.pair(), None);

        let whole = CodingInput::read(0, &json!({"system": "s", "code": "a", "version": "1"}));
        assert_eq!(whole.problem(), None);
        assert_eq!(whole.pair(), Some(("s", "a")));
        assert_eq!(whole.version.as_deref(), Some("1"));

        assert_eq!(
            CodingInput::read(0, &json!({"system": "s"})).problem(),
            Some(CodingProblem::NoCode)
        );
        assert_eq!(
            CodingInput::read(0, &json!({"display": "A"})).problem(),
            Some(CodingProblem::NoSystemOrCode)
        );
    }

    #[test]
    fn the_codings_of_a_codeable_concept_keep_their_positions() {
        let cc = json!({"coding": [{"code": "a"}, {"system": "s", "code": "b"}]});
        let codings = codeable_concept_codings(&cc);
        assert_eq!(codings.len(), 2);
        assert_eq!(codings[1].index, 1);
        assert_eq!(codings[1].pair(), Some(("s", "b")));

        assert!(codeable_concept_codings(&json!({"text": "only text"})).is_empty());
        assert_eq!(
            codeable_concept_codings(&json!({"coding": {"system": "s", "code": "b"}})).len(),
            1
        );
    }

    #[test]
    fn a_problem_is_a_warning_on_the_coding() {
        let issue = problem_issue(CodingProblem::NoCode, &cc_coding_path(3));
        assert_eq!(issue.severity, "warning");
        assert_eq!(issue.fhir_code, "invalid");
        assert_eq!(issue.tx_code, "invalid-data");
        assert_eq!(
            issue.expression.as_deref(),
            Some("CodeableConcept.coding[3]")
        );
        assert!(issue.text.contains("no code"));
        assert!(is_problem_issue(&issue));
    }

    fn pin(name: &str, value: &str) -> Value {
        json!({"name": name, "valueCanonical": value})
    }

    #[test]
    fn the_same_version_twice_is_the_same_as_once() {
        let params = vec![
            pin("system-version", "http://x|1.0.0"),
            pin("system-version", "http://x|1.0.0"),
            pin("system-version", "http://y|2.0.0"),
            pin("force-system-version", "http://x|3.0.0"),
        ];
        assert!(ensure_version_params_agree(&params).is_ok());
    }

    #[test]
    fn two_default_versions_of_one_code_system_are_refused() {
        let params = vec![
            pin("system-version", "http://x|1.0.0"),
            pin("system-version", "http://x|1.2.0"),
        ];
        let Err(HtsError::VersionError {
            message_id,
            message,
        }) = ensure_version_params_agree(&params)
        else {
            panic!("expected a version error");
        };
        assert_eq!(message_id, "SYSTEM_VERSION_MULTIPLE_DEFAULT");
        for part in ["http://x", "1.0.0", "1.2.0"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn two_forced_versions_of_one_code_system_are_refused() {
        let params = vec![
            pin("force-system-version", "http://x|1.0.0"),
            pin("force-system-version", "http://x|1.2.0"),
        ];
        let Err(HtsError::VersionError { message_id, .. }) = ensure_version_params_agree(&params)
        else {
            panic!("expected a version error");
        };
        assert_eq!(message_id, "SYSTEM_VERSION_MULTIPLE_OVERRIDE");
    }
}
