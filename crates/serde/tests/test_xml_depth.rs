#![cfg(all(feature = "xml", feature = "R4"))]

use helios_serde::xml::{from_xml_str, xml_str_to_json_value};

const WORKER_STACK: usize = 2 * 1024 * 1024;

fn nested(open: &str, close: &str, depth: usize, root: &str) -> String {
    format!(
        "<{root} xmlns=\"http://hl7.org/fhir\">{}{}</{root}>",
        open.repeat(depth),
        close.repeat(depth)
    )
}

const DEEPEST_EXTENSIONS: usize = 63;

fn nested_extensions(depth: usize) -> String {
    format!(
        "<Patient xmlns=\"http://hl7.org/fhir\">{}<extension url=\"http://example.org/x\"><valueString value=\"v\"/></extension>{}</Patient>",
        "<extension url=\"http://example.org/x\">".repeat(depth - 1),
        "</extension>".repeat(depth - 1)
    )
}

fn on_worker_stack<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(WORKER_STACK)
        .spawn(run)
        .unwrap()
        .join()
        .unwrap()
}

fn refuses(xml: String) -> String {
    on_worker_stack(move || {
        from_xml_str::<helios_fhir::r4::Resource>(&xml)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default()
    })
}

#[test]
fn refuses_unknown_elements_nested_without_bound() {
    let message = refuses(nested("<a>", "</a>", 10_000, "Patient"));
    assert!(message.contains("nested"), "{message}");
}

#[test]
fn refuses_extensions_nested_without_bound() {
    let message = refuses(nested(
        "<extension url=\"http://example.org/x\">",
        "</extension>",
        10_000,
        "Patient",
    ));
    assert!(message.contains("nested"), "{message}");
}

#[test]
fn refuses_parameter_parts_nested_without_bound() {
    let xml = format!(
        "<Parameters xmlns=\"http://hl7.org/fhir\"><parameter><name value=\"p\"/>{}{}</parameter></Parameters>",
        "<part><name value=\"p\"/>".repeat(10_000),
        "</part>".repeat(10_000)
    );
    let message = refuses(xml);
    assert!(message.contains("nested"), "{message}");
}

#[test]
fn refuses_nesting_into_a_json_value() {
    let xml = nested("<a>", "</a>", 10_000, "Patient");
    let message = on_worker_stack(move || {
        from_xml_str::<serde_json::Value>(&xml)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default()
    });
    assert!(message.contains("nested"), "{message}");
}

#[test]
fn reads_a_questionnaire_nested_as_deep_as_real_ones() {
    let xml = format!(
        "<Questionnaire xmlns=\"http://hl7.org/fhir\"><status value=\"draft\"/>{}{}</Questionnaire>",
        "<item><linkId value=\"i\"/><type value=\"group\"/>".repeat(40),
        "</item>".repeat(40)
    );
    let read = on_worker_stack(move || {
        from_xml_str::<helios_fhir::r4::Resource>(&xml)
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    assert_eq!(read, Ok(()));
}

#[test]
fn reads_extensions_nested_as_deep_as_json_holds() {
    let xml = nested_extensions(DEEPEST_EXTENSIONS);
    let read = on_worker_stack(move || {
        from_xml_str::<helios_fhir::r4::Resource>(&xml)
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    assert_eq!(read, Ok(()));
}

#[test]
fn converts_the_deepest_extensions_to_json_that_reads_back_from_text() {
    let xml = nested_extensions(DEEPEST_EXTENSIONS);
    let value = on_worker_stack(move || {
        xml_str_to_json_value::<helios_fhir::r4::Resource>(&xml).map_err(|e| e.to_string())
    })
    .unwrap();
    let mut extension = &value["extension"][0];
    let mut depth = 1;
    while let Some(inner) = extension.get("extension") {
        extension = &inner[0];
        depth += 1;
    }
    assert_eq!(depth, DEEPEST_EXTENSIONS);
    assert_eq!(extension["valueString"], "v");

    let text = serde_json::to_string(&value).unwrap();
    let read_back: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(read_back, value);
}

#[test]
fn refuses_to_convert_extensions_json_cannot_read_back() {
    for depth in [DEEPEST_EXTENSIONS + 1, 100, 127] {
        let xml = nested_extensions(depth);
        let message = on_worker_stack(move || {
            xml_str_to_json_value::<helios_fhir::r4::Resource>(&xml)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default()
        });
        assert!(message.contains("nested"), "{depth}: {message}");
    }
}

#[test]
fn names_the_nesting_limit_once() {
    let message = refuses(nested_extensions(1_000));
    assert_eq!(message, "XML elements are nested more than 128 deep");
}

#[test]
fn refuses_to_convert_elements_nested_without_bound() {
    let xml = nested("<a>", "</a>", 10_000, "Patient");
    let message = on_worker_stack(move || {
        xml_str_to_json_value::<helios_fhir::r4::Resource>(&xml)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default()
    });
    assert!(message.contains("nested"), "{message}");
}
