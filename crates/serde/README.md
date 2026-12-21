# helios-serde

Version-agnostic serialization for FHIR resources (R4, R4B, R5, R6).

## Features

**JSON** support is always available — no extra feature flags required.

**XML** support requires the `xml` feature flag:

```toml
[dependencies]
helios-serde = { version = "...", features = ["xml"] }
```

### Narrative in XML

`text.div` is the one string of a resource that FHIR XML carries as markup. The XML serializer writes it from the FHIR narrative allowlist (`helios_serde::xml::narrative`): scripts, frames, embedded objects, event-handler attributes and `javascript:` links are removed, and a value that is not a single XHTML `div` is written as text. A narrative with nothing to remove is written unchanged. JSON output carries the stored string as it is, so a client that renders a narrative from JSON has to treat it as untrusted HTML.

### Performance note

Enabling the `xml` feature introduces a ~2% overhead on JSON deserialization. For optimal performance, do not enable it if you don't need XML support.
