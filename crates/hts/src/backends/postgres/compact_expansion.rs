//! The form a computed expansion is kept in: a few allocations for the whole
//! list instead of several for each code.
//!
//! An [`ExpansionContains`] takes 200 bytes before its strings, and repeats
//! the system and version of its neighbours. Here all codes and displays
//! share one text, each `(system, version)` is stored once, and the fields a
//! backend expansion seldom fills are kept only for the codes that have them.
//! A request gets an [`ExpansionContains`] for the codes of its page alone.

use indexmap::IndexSet;

use crate::backends::response_cache::text;
use crate::state::{CacheCost, json_cost};
use crate::types::{
    ExpandRequest, ExpandResponse, ExpansionContains, ExpansionContainsDesignation,
    ExpansionContainsProperty,
};

/// A code list, in its order. Boxed slices hold no spare capacity, so
/// [`CacheCost`] charges what is really allocated.
#[derive(Default)]
pub(crate) struct CompactExpansion {
    /// Code and display of every entry, one after the other.
    texts: Box<str>,
    entries: Box<[Entry]>,
    /// The distinct `(system, version)` pairs.
    sources: Box<[(String, Option<String>)]>,
    /// By entry index, ascending.
    details: Box<[(usize, Details)]>,
}

/// One code. Its texts start where those of the previous entry end.
struct Entry {
    code_end: usize,
    /// Equal to `code_end` without a display or with an empty one.
    display_end: usize,
    /// Index into [`CompactExpansion::sources`].
    source: u32,
    has_display: bool,
    is_abstract: Option<bool>,
    inactive: Option<bool>,
}

/// The fields most codes leave empty.
struct Details {
    designations: Vec<ExpansionContainsDesignation>,
    properties: Vec<ExpansionContainsProperty>,
    extensions: Vec<serde_json::Value>,
    contains: CompactExpansion,
}

impl From<Vec<ExpansionContains>> for CompactExpansion {
    fn from(codes: Vec<ExpansionContains>) -> Self {
        let text_bytes = codes.iter().map(|c| c.code.len() + text(&c.display)).sum();
        let mut texts = String::with_capacity(text_bytes);
        let mut entries = Vec::with_capacity(codes.len());
        let mut sources = IndexSet::new();
        let mut details = Vec::new();
        for (index, code) in codes.into_iter().enumerate() {
            texts.push_str(&code.code);
            let code_end = texts.len();
            texts.push_str(code.display.as_deref().unwrap_or_default());
            let source = sources.insert_full((code.system, code.version)).0;
            entries.push(Entry {
                code_end,
                display_end: texts.len(),
                source: u32::try_from(source).expect("fewer sources than codes in memory"),
                has_display: code.display.is_some(),
                is_abstract: code.is_abstract,
                inactive: code.inactive,
            });
            if !(code.designations.is_empty()
                && code.properties.is_empty()
                && code.extensions.is_empty()
                && code.contains.is_empty())
            {
                details.push((
                    index,
                    Details {
                        designations: code.designations,
                        properties: code.properties,
                        extensions: code.extensions,
                        contains: code.contains.into(),
                    },
                ));
            }
        }
        Self {
            texts: texts.into_boxed_str(),
            entries: entries.into_boxed_slice(),
            sources: sources.into_iter().collect(),
            details: details.into_boxed_slice(),
        }
    }
}

impl CompactExpansion {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The page of the codes that `req` asks for with its `filter` (a
    /// substring of code or display, in any case), `offset` and `count`.
    pub(super) fn page(&self, req: &ExpandRequest) -> ExpandResponse {
        let offset = req.offset.unwrap_or(0) as usize;
        let count = req.count.map_or(usize::MAX, |c| c as usize);
        let (total, contains) = match req.filter.as_deref().map(str::to_lowercase) {
            Some(filter) => {
                let mut total = 0;
                let mut page = Vec::new();
                for index in (0..self.len()).filter(|&i| self.matches(i, &filter)) {
                    if total >= offset && page.len() < count {
                        page.push(self.get(index));
                    }
                    total += 1;
                }
                (total, page)
            }
            None => {
                let page = (0..self.len()).skip(offset).take(count);
                (self.len(), page.map(|index| self.get(index)).collect())
            }
        };
        ExpandResponse {
            total: Some(total as u32),
            offset: req.offset,
            contains,
            warnings: vec![],
        }
    }

    fn matches(&self, index: usize, lowercase_filter: &str) -> bool {
        let (code, display) = self.texts(index);
        code.to_lowercase().contains(lowercase_filter)
            || display.is_some_and(|d| d.to_lowercase().contains(lowercase_filter))
    }

    /// Code and display of one entry.
    fn texts(&self, index: usize) -> (&str, Option<&str>) {
        let entry = &self.entries[index];
        let start = index
            .checked_sub(1)
            .map_or(0, |previous| self.entries[previous].display_end);
        (
            &self.texts[start..entry.code_end],
            entry
                .has_display
                .then(|| &self.texts[entry.code_end..entry.display_end]),
        )
    }

    /// One entry with all its fields.
    fn get(&self, index: usize) -> ExpansionContains {
        let entry = &self.entries[index];
        let (code, display) = self.texts(index);
        let (system, version) = self.sources[entry.source as usize].clone();
        let mut contains = ExpansionContains {
            system,
            version,
            code: code.to_owned(),
            display: display.map(str::to_owned),
            is_abstract: entry.is_abstract,
            inactive: entry.inactive,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        };
        if let Ok(found) = self.details.binary_search_by_key(&index, |(i, _)| *i) {
            let details = &self.details[found].1;
            contains.designations = details.designations.clone();
            contains.properties = details.properties.clone();
            contains.extensions = details.extensions.clone();
            contains.contains = details.contains.to_vec();
        }
        contains
    }

    pub(super) fn to_vec(&self) -> Vec<ExpansionContains> {
        (0..self.len()).map(|index| self.get(index)).collect()
    }

    /// Bytes allocated behind this value.
    fn heap_bytes(&self) -> usize {
        let sources = self.sources.iter().map(|(s, v)| s.len() + text(v));
        self.texts.len()
            + size_of_val(&*self.entries)
            + size_of_val(&*self.sources)
            + sources.sum::<usize>()
            + size_of_val(&*self.details)
            + self
                .details
                .iter()
                .map(|(_, d)| d.heap_bytes())
                .sum::<usize>()
    }
}

impl Details {
    fn heap_bytes(&self) -> usize {
        let json = |values: &[serde_json::Value]| values.iter().map(json_cost).sum::<usize>();
        let designations = self.designations.iter().map(|d| {
            size_of_val(d)
                + text(&d.language)
                + text(&d.use_system)
                + text(&d.use_code)
                + d.value.len()
                + json(&d.extensions)
        });
        let properties = self
            .properties
            .iter()
            .map(|p| size_of_val(p) + p.code.len() + p.value_type.len() + p.value.len());
        designations.sum::<usize>()
            + properties.sum::<usize>()
            + json(&self.extensions)
            + self.contains.heap_bytes()
    }
}

impl CacheCost for CompactExpansion {
    fn cache_cost(&self) -> usize {
        size_of::<Self>() + self.heap_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn code(system: &str, code: &str, display: Option<&str>) -> ExpansionContains {
        ExpansionContains {
            system: system.into(),
            version: None,
            code: code.into(),
            display: display.map(str::to_owned),
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        }
    }

    /// Codes that differ in every field, some of them equal to another.
    fn codes() -> Vec<ExpansionContains> {
        let designation = ExpansionContainsDesignation {
            language: Some("es".into()),
            use_system: Some("http://use".into()),
            use_code: Some("synonym".into()),
            value: "Corazón".into(),
            extensions: vec![json!({"url": "http://d", "valueCode": "x"})],
        };
        let property = ExpansionContainsProperty {
            code: "status".into(),
            value_type: "Code".into(),
            value: "active".into(),
        };
        let nested = ExpansionContains {
            version: Some("9".into()),
            properties: vec![property.clone()],
            contains: vec![code("c", "grandchild", None)],
            ..code("c", "child", Some("Child"))
        };
        vec![
            code("a", "Heart", Some("Heart structure")),
            ExpansionContains {
                version: Some("1".into()),
                is_abstract: Some(true),
                ..code("a", "1", Some("ÉTAGE"))
            },
            ExpansionContains {
                version: Some("2".into()),
                inactive: Some(false),
                ..code("a", "1", None)
            },
            code("b", "", Some("")),
            ExpansionContains {
                designations: vec![designation],
                properties: vec![property],
                extensions: vec![json!({"url": "http://e", "valueBoolean": true})],
                contains: vec![nested, code("c", "leaf", None)],
                is_abstract: Some(false),
                inactive: Some(true),
                ..code("b", "corazón", Some("心臓 heart"))
            },
            code("a", "Heart", Some("Heart structure")),
            code("a", "last", None),
        ]
    }

    #[test]
    fn every_field_survives() {
        let codes = codes();
        let compact = CompactExpansion::from(codes.clone());
        assert_eq!(compact.to_vec(), codes);
        assert_eq!(compact.sources.len(), 4, "each source is stored once");
        assert_eq!(compact.details.len(), 1, "only where there are any");
        assert!(CompactExpansion::from(vec![]).to_vec().is_empty());
    }

    #[test]
    fn pages_and_filters_answer_as_over_the_plain_list() {
        let codes = codes();
        let compact = CompactExpansion::from(codes.clone());
        for filter in [None, Some(""), Some("HEART"), Some("étage"), Some("none")] {
            let matching: Vec<_> = codes
                .iter()
                .filter(|c| {
                    let lower = filter.unwrap_or_default().to_lowercase();
                    let display = c.display.as_deref().unwrap_or_default();
                    c.code.to_lowercase().contains(&lower)
                        || display.to_lowercase().contains(&lower)
                })
                .cloned()
                .collect();
            for offset in [None, Some(0), Some(1), Some(3), Some(7), Some(u32::MAX)] {
                for count in [None, Some(0), Some(1), Some(2), Some(100)] {
                    let answer = compact.page(&ExpandRequest {
                        filter: filter.map(str::to_owned),
                        offset,
                        count,
                        ..Default::default()
                    });
                    let expected: Vec<_> = matching
                        .iter()
                        .skip(offset.unwrap_or(0) as usize)
                        .take(count.map_or(usize::MAX, |c| c as usize))
                        .cloned()
                        .collect();
                    let case = format!("{filter:?} {offset:?} {count:?}");
                    assert_eq!(answer.contains, expected, "{case}");
                    assert_eq!(answer.total, Some(matching.len() as u32), "{case}");
                    assert_eq!(answer.offset, offset, "{case}");
                    assert!(answer.warnings.is_empty(), "{case}");
                }
            }
        }
    }

    #[test]
    fn the_cost_covers_the_rare_fields() {
        let cost = |codes: Vec<ExpansionContains>| CompactExpansion::from(codes).cache_cost();
        let long = "x".repeat(10_000);
        let plain = cost(vec![code("a", "1", None)]);
        let nested = code("a", "2", Some(&long));
        for with in [
            ExpansionContains {
                contains: vec![nested],
                ..code("a", "1", None)
            },
            ExpansionContains {
                extensions: vec![json!({ "valueString": long })],
                ..code("a", "1", None)
            },
            code("a", "1", Some(&long)),
            code(&long, "1", None),
        ] {
            assert!(cost(vec![with]) > plain + 9_990);
        }
    }
}
