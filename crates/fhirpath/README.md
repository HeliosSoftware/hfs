# helios-fhirpath 

This is an implementation of HL7's [FHIRPath Specification - 3.0.0-ballot](https://hl7.org/fhirpath/2025Jan/) written in Rust.

This implementation is available for testing in Brian Postlethwaite's [FHIRPath Lab](https://fhirpath-lab.com/FhirPath?expression=trace('trc').given.join('%20')%0A.combine(family).join('%2C%20')&engine=Helios%20Software%20(R4B)&context=name&resourceJson=N4KABGBEBOCmDOB7ArtAxrAKgTwA60gC4oAFAQwBcBLWAOwsgBpwoqATIqWADzIFtcAGwLMIkdnWoAzGtE4BtFhFARVUZPALFIG5GUFMlqyBTxawKtcbSI2VWgHMFRqxZeuo8bPAqw+nSAALCgpcQgB6cN9oPntEQUQHbAA6QMEAdmTEaAdwgGFbWABlb18+cIA3ACYAWgAGKrqAZkMPK0gbNnNIAFkAJUh3NQBfIbAAXXdh0XavHz8A1FpCRHZCAEZkquSmgDZk9YAWfYBWAE4TrfXMuoPW9or9ZG71qqbDk-u1SHxoKltOJZXJAfGRoAxtI06ut6id6rtBq5pu5IGR4PAqA5aLA5MQge07PAhGRsAEAIJoPiwMAACVg+gogTQYIIUyMowg4xmqLQ1Aq5go0Ge3No-HMijU+LEGm6iCkMjQVH0X2MUn4VEEpO0eUC+ip0HgKrEDio-NozjakBIsGiRuMACkxYb3JMRjNlCiZYt4HoDO7jCazRaPJB7VR-C72f6pepNAE+GQJOb-WI1bFNQEAOr2NhIOQpqCBujB4HW20FsSOqnO1xclG-f4cPFjSB0JtQKFVRFWDmqXt1sS+YQ2fzECWqGM6OPaQKIKndiDIyUouZlAK4WfYu2QR6CZ4BAAUzQAlGATueTmBdod0i0C1PugB3bIAa230DItDfxHWUaMk9XBZtA3RAt3vXd920I8mlPd51jqM9dnWO9PWnKA+EQAAjDURBRD8v04Ko-2XYFANHKAQLAlEIO6aDTwvS8AA5GPebcvW0eIOHvBsAWbS02wCRojgXPt2RYAdCzbHF430XCxGw8FAgAEUoF4znSQ4aleGoqk+bkAH0FMZFTfEBIxW24XxaAxUCSwnFtUAMGcQjCSI0kybJcikQIqGgcIikFZBeVQWAlNgGRaCoahQPCXBKBoegaiMwJMHDOSQxokysDSgJ1nUzTtN0zAjkIJoTkID5YUIOo6hExcjFdMAlygLoMDRWA2AAIUQeJ6XNYg1UETRuTINg2DgdE7MndioFned71MfAAkwxBGW3XxLICE53jAABROBH03MAArAa00U-CgADUNWERgwD6RNaBWx87uutAICaM4vu3QR7HFFttsOPaDqOgK6ome9FVMAISGEc76GuwRhG3QlBSoXkAge+xnu3UFTO0N7t1wRBQUEAougCT7vu4nFGzMy1QXBXL8q02pdPB3t6s5bkbHoMgMbHf88NgQR4tA+AfNwOySLaKBOnsJxBdl+zle+MiAmCUIIiiHFYloeJEhSdyshyfJChKeZymqepkPWO1LU6boADlwaRMZOTGTnVAk75RXnPiQzTDUtRa5AwB6ME0ECABL+2oH0oOMwD-jLLoGz+rAcdlZjS1HI1lzteNzzwm83z-MC4K4DCiKov+WhwkCZAE1oP3YBqRBH1oGpcDgGRuDj4EaICv5HACS7Ltdnt3YmT2K0LU1iyV2XIE66PaGjuxeVZNpGrdFEh1gEdpZV5f1eAzd0stGiAgAaiaJowAPN50lPL6WKqdJJ697mUVG8aEENMndoM0ghzkvu0Ra3QVprTnpAX6W4l6WkBsDWAh1QLHQYGMH27QoYhytHDeAF1EbI1gajP4AsoBYyeh3OOIIKCqTHujWhxNSbk26FTM4zDaa8TcMrOhYIIRQDyhpVmOlPieymPeBwUlcRQCkH4WSRNuHthzp4ehTNITQi7GyEY4luTNzICaRwAB5HIn4qAAC8xYZ3xDAcKOI6AYACKYhw5irHRXrnbFgoxhhAA&terminologyserver=https%3A%2F%2Fsqlonfhir-r4.azurewebsites.net%2Ffhir).

An open test server is available at https://fhirpath.heliossoftware.com/ for experimentation and evaluation.

## Table of Contents
 - [About FHIRPath](#about-fhirpath)
   - [FHIR Specification and Resource Validation](#fhir-specification-and-resource-validation)
   - [FHIR Search Parameter Definitions](#fhir-search-parameter-definitions)
   - [FHIR Implementation Guides](#fhir-implementation-guides)
   - [Clinical Decision Support](#clinical-decision-support)
   - [Terminology Service Integration](#terminology-service-integration)
   - [FHIR Resource Mapping and Transformation](#fhir-resource-mapping-and-transformation)
   - [SQL on FHIR](#sql-on-fhir)
 - [Features Implemented](#features-implemented)
   - [Expressions](#expressions)
   - [Functions](#functions)
   - [Regular Expression Size Limit](#regular-expression-size-limit)
   - [Operations](#operations)
   - [Aggregates](#aggregates)
   - [Lexical Elements](#lexical-elements)
   - [Environment Variables](#environment-variables)
   - [Types and Reflection](#types-and-reflection)
   - [Type Safety and Strict Evaluation](#type-safety-and-strict-evaluation)
   - [FHIR-Specific Functions](#fhir-specific-functions)
 - [Architecture](#architecture)
   - [Overview](#overview)
   - [FHIR Version Support](#fhir-version-support)
   - [Evaluation Context](#evaluation-context)
   - [Type System and Namespace Resolution](#type-system-and-namespace-resolution)
   - [Code Generation Integration](#code-generation-integration)
   - [Function Module Architecture](#function-module-architecture)
 - [Executables](#executables)
   - [`fhirpath-cli` - Command Line Interface](#fhirpath-cli---command-line-interface)
   - [`fhirpath-server` - HTTP Server](#fhirpath-server---http-server)
 - [Performance](#performance)

## About FHIRPath

FHIRPath is a path-based navigation and extraction language for healthcare data that is used in many different contexts within healthcare IT systems. Here are the main places where FHIRPath is implemented and used:

### FHIR Specification and Resource Validation

FHIRPath is used to define and express constraints and co-occurrence rules in FHIR resources within the FHIR specification.

**Example (Validation Invariant):**
```fhirpath
reference.startsWith('#').not() or 
($context.reference.substring(1) in $resource.contained.id)
```

This invariant ensures that a local reference in a resource actually points to a contained resource that exists, checking that the reference (if it starts with "#") points to a valid contained resource ID.

**Relevant Specification Link:**
- [FHIR Validation](https://www.hl7.org/fhir/validation.html)
- [FHIRPath in FHIR R4](https://www.hl7.org/fhir/R4/fhirpath.html)

### FHIR Search Parameter Definitions

FHIRPath defines what contents a search parameter refers to in FHIR resources.

**Example (Search Parameter Path):**
```fhirpath
Patient.name.given
```

This path is used in a search parameter definition to specify that the search parameter applies to a patient's given names.

**More Complex Example:**
```fhirpath
Patient.extension('http://example.org/myExtension').value
```

This path is used to create a search parameter that indexes values from a specific extension.

**Relevant Specification Link:**
- [Search Parameter Resource](https://www.hl7.org/fhir/searchparameter.html)
- [FHIRPath Expressions](https://smilecdr.com/docs/fhir_standard/fhirpath_expressions.html)

### FHIR Implementation Guides

FHIRPath is used to express constraints in implementation guides, particularly for profile definitions.

**Example (Profile Constraint):**
```fhirpath
telecom.where(system='phone').exists() or telecom.where(system='email').exists()
```

This constraint requires that a resource has at least one telecom with either a phone or email system.

**Example (Slicing Discriminator):**
```fhirpath
Observation.category
```

This path is used as a discriminator for slicing, meaning the category element will define uniqueness in sliced arrays.

**Relevant Specification Link:**
- [Profiling FHIR](https://www.hl7.org/fhir/profiling.html)
- [StructureDefinition Resource](https://www.hl7.org/fhir/structuredefinition.html)

### Clinical Decision Support

FHIRPath is used in clinical decision support systems, particularly within CDS Hooks and smart apps.

**Example (CDS Hook Prefetch Template):**
```json
"prefetch": {
  "patient": "Patient/{{context.patientId}}",
  "medications": "MedicationRequest?patient={{context.patientId}}&status=active",
  "conditions": "Condition?patient={{context.patientId}}&clinicalStatus=active&_fhirpath=code.memberOf('http://example.org/ValueSet/ChronicConditions')"
}
```

This prefetch template uses FHIRPath to filter conditions to only those with codes in a specific value set.

**Example (Clinical Rule):**
```fhirpath
Observation.where(code.coding.system='http://loinc.org' and code.coding.code='8480-6')
  .value.quantity > 140
```

This expression identifies systolic blood pressure observations with values above 140.

**Relevant Specification Link:**
- [CDS Hooks](https://cds-hooks.hl7.org/)
- [FHIR Clinical Reasoning Module](https://www.hl7.org/fhir/clinicalreasoning-module.html)
- [CDS on FHIR](https://build.fhir.org/clinicalreasoning-cds-on-fhir.html)

### Terminology Service Integration

FHIRPath provides access to terminology services through a %terminologies object. This implementation supports all standard terminology operations.

**⚠️ IMPORTANT: There is no default terminology server**

Terminology operations send codes taken from the resource being evaluated — potentially patient data — to the terminology server. The evaluator therefore never contacts a server you did not name: if none is configured, `%terminologies.*` and `memberOf()` fail with an error telling you what to set, rather than silently calling a public server.

You must point it at a terminology server you trust. Some options:

- **[HTS](../hts/README.md)**, the terminology server in this workspace — run it yourself, or use `https://hts.heliossoftware.com`. HTS serves operations at the **root** of its base URL (no `/r4` or `/r5` path segment).
- **`https://tx.fhir.org/r4/`** (or `/r5/`), HL7's public **test** server — fine for experimentation, but it is rate-limited, has no SLA, and should not be sent production data.

The base URL you configure is used verbatim; no FHIR-version path segment is appended to it.

**Configuring a Terminology Server:**
```bash
# Via environment variable
export FHIRPATH_TERMINOLOGY_SERVER=https://your-terminology-server.com/fhir

# Via CLI option
fhirpath-cli --terminology-server https://your-terminology-server.com/fhir ...

# Via server option
fhirpath-server --terminology-server https://your-terminology-server.com/fhir
```

Terminology requests time out after **30 seconds** by default, so an unresponsive
server cannot hang evaluation indefinitely. Override it with
`FHIRPATH_TERMINOLOGY_TIMEOUT`, in whole seconds:

```bash
# Allow slow ValueSet expansions up to two minutes
export FHIRPATH_TERMINOLOGY_TIMEOUT=120

# 0 disables the timeout entirely (waits forever — use with care)
export FHIRPATH_TERMINOLOGY_TIMEOUT=0
```

Values that cannot be parsed as a non-negative integer fall back to the 30s default.

A successful response body is read up to **64 MiB** (after decompression). A larger
one is not buffered: the lookup fails with an error naming
`FHIRPATH_TERMINOLOGY_MAX_RESPONSE_BYTES`, the variable that sets the limit in bytes
(`0` disables it; an unparseable value falls back to the default). Of an error
response, only the first 64 KiB are read.

A redirect from the terminology server is followed only when it stays on the same
scheme, host and port (for example `/fhir` to `/fhir/`), at most 10 times. A
redirect to any other origin is not followed: the call fails with the 3xx status,
and nothing is sent to the host the redirect named.

Within one evaluation, identical terminology lookups are sent once and then
answered from a cache. "Identical" means the same operation, server and
arguments, e.g. the same code checked against the same ValueSet by `memberOf()`.
Concurrent identical lookups wait for the one already in flight. A lookup that
failed for a lasting reason (a 4xx answer such as an unknown ValueSet, or a
response body that is not JSON) is answered from the cache too. A transient
failure (a timeout, a connection error, a response body that could not be read,
or an HTTP 408 or 5xx answer (except 501, and except a 503 that carries
`Retry-After`) that outlasts the client's own retries of 502/503/504/530) is not
kept: callers already waiting on that request get the failure, and the next
identical lookup sends the request again, counting as a new call against the cap
below. A rate-limited answer, an HTTP 429 or a 503 that carries `Retry-After`,
is kept instead until the retry time the server gave (delta-seconds or an HTTP
date; 1 s for a 429 without one; at most 60 s), counted from the end of the
client's own retries. Until then identical lookups get that failure from the
cache, send nothing and do not count against the cap; the first identical lookup
after that time sends the request again and counts. Evaluation does not wait for
the retry time. The cache belongs to the `EvaluationContext` (shared with its
clones and child contexts, dropped with it). A caller that builds several
contexts for one request can put them on one session with
`EvaluationContext::terminology_session()` and `set_terminology_session()`.
The number of remote calls per session is capped at **1000** by default: each
distinct lookup counts once; a transient failure is not cached, so the next
identical lookup sends the request again and counts again; a rate-limited answer
is held until its retry time, and the lookup counts again only when it is sent
after that (the client's own retries of 502/503/504/530 within one call do not
count separately); answers served from the cache do not count. Exceeding the cap
fails the evaluation with an error naming
`FHIRPATH_TERMINOLOGY_MAX_CALLS`:

```bash
# Allow up to 5000 terminology server calls per evaluation
export FHIRPATH_TERMINOLOGY_MAX_CALLS=5000

# 0 disables the limit
export FHIRPATH_TERMINOLOGY_MAX_CALLS=0
```

With the cap disabled (`0`), the session's cache is unbounded for as long as the
session lives.

Values that cannot be parsed fall back to the default.

Terminology failures are `EvaluationError::TerminologyError` and the cap is
`EvaluationError::TerminologyCallLimit`. `evaluate_expression_typed` returns them
typed (`ExpressionError::is_terminology_error()` / `is_terminology_call_limit()`);
`evaluate_expression` returns the same message text as before.

**Supported %terminologies Functions:**
```fhirpath
# Expand a ValueSet
%terminologies.expand('http://hl7.org/fhir/ValueSet/administrative-gender')

# Lookup code details
%terminologies.lookup(Observation.code.coding.first())

# Validate against ValueSet
%terminologies.validateVS('http://hl7.org/fhir/ValueSet/observation-vitalsignresult', Observation.code.coding.first())

# Validate against CodeSystem
%terminologies.validateCS('http://loinc.org', Observation.code.coding.first())

# Check code subsumption
%terminologies.subsumes('http://snomed.info/sct', '73211009', '5935008')

# Translate using ConceptMap
%terminologies.translate('http://hl7.org/fhir/ConceptMap/cm-address-use-v2', Patient.address.use)
```

**memberOf Function:**
```fhirpath
# Check if a coding is member of a ValueSet
Observation.code.coding.where(memberOf('http://hl7.org/fhir/ValueSet/observation-vitalsignresult'))
```

**Example with Parameters:**
```fhirpath
# Expand with count limit
%terminologies.expand('http://hl7.org/fhir/ValueSet/languages', {'count': '10'})

# Validate with language parameter
%terminologies.validateVS('http://hl7.org/fhir/ValueSet/condition-clinical', 
                         Condition.clinicalStatus.coding.first(), 
                         {'language': 'es'})
```

**Relevant Specification Link:**
- [FHIRPath Terminology Services](https://www.hl7.org/fhir/fhirpath.html#txapi)
- [FHIR Terminology Service](https://www.hl7.org/fhir/terminology-service.html)

###  FHIR Resource Mapping and Transformation

FHIRPath is used to map between different FHIR versions or between FHIR and other formats.

**Example (Mapping Rule):**
```fhirpath
source.telecom.where(system='phone').value
```

This expression might be used in a mapping language to extract phone numbers from a source resource.

**Relevant Specification Link:**
- [FHIR Mapping Language](https://www.hl7.org/fhir/mapping-language.html)

### SQL on FHIR

The SQL on FHIR specification leverages FHIRPath to define flattened tabular views of FHIR data that can be queried using standard SQL.

**Example ViewDefinition:**
```json
{
  "resourceType": "ViewDefinition",
  "id": "patient-demographics",
  "name": "PatientDemographics",
  "title": "Basic Patient Demographics",
  "description": "A flattened view of key patient demographic information",
  "from": {
    "resourceType": "Patient"
  },
  "select": [
    {
      "column": [
        {"name": "id", "path": "getResourceKey()"},
        {"name": "birth_date", "path": "birthDate"},
        {"name": "gender", "path": "gender"},
        {"name": "first_name", "path": "name.where(use='official').given.first()"},
        {"name": "last_name", "path": "name.where(use='official').family"},
        {"name": "ssn", "path": "identifier.where(system='http://hl7.org/fhir/sid/us-ssn').value"},
        {"name": "email", "path": "telecom.where(system='email').value"},
        {"name": "phone", "path": "telecom.where(system='phone' and use='mobile').value"},
        {"name": "address_line", "path": "address.where(use='home').line.join(', ')"},
        {"name": "city", "path": "address.where(use='home').city"},
        {"name": "state", "path": "address.where(use='home').state"},
        {"name": "postal_code", "path": "address.where(use='home').postalCode"}
      ]
    }
  ]
}
```

**Relevant Specification Link:**
- [SQL on FHIR](http://hl7.org/fhir/uv/sql-on-fhir/)

## Features Implemented

**Legend:**
*   ✅ Implemented
*   🟡 Partially Implemented (Basic functionality, known limitations)
*   ❌ Not Implemented
*   🚧 In Progress
*   (STU) - Standard for Trial Use in the specification
    
### [Expressions](https://hl7.org/fhirpath/2025Jan/#expressions)
    
*   [Literals](https://hl7.org/fhirpath/2025Jan/#literals)
    *   [Boolean](https://hl7.org/fhirpath/2025Jan/#boolean): ✅
    *   [String](https://hl7.org/fhirpath/2025Jan/#string): ✅
    *   [Integer](https://hl7.org/fhirpath/2025Jan/#integer): ✅
    *   [Long](https://hl7.org/fhirpath/2025Jan/#long) (STU): 🟡 (Parser support, runtime implementation gaps)
    *   [Decimal](https://hl7.org/fhirpath/2025Jan/#decimal): ✅
    *   [Date](https://hl7.org/fhirpath/2025Jan/#date): ✅ (Full parsing and arithmetic support)
    *   [Time](https://hl7.org/fhirpath/2025Jan/#time): ✅ (Full parsing and comparison support)
    *   [DateTime](https://hl7.org/fhirpath/2025Jan/#datetime): ✅ (Full parsing, timezone and arithmetic support)
    *   [Quantity](https://hl7.org/fhirpath/2025Jan/#quantity): 🟡 (Basic value/unit storage, limited unit conversion)
        *   [Time-valued Quantities](https://hl7.org/fhirpath/2025Jan/#time-valued-quantities): 🟡 (Keywords parsed, conversion implementation needed)
    
### [Functions](https://hl7.org/fhirpath/2025Jan/#functions)
    
*   [Existence](https://hl7.org/fhirpath/2025Jan/#existence)
    *   [empty()](https://hl7.org/fhirpath/2025Jan/#empty--boolean): ✅
    *   [exists()](https://hl7.org/fhirpath/2025Jan/#existscriteria--expression--boolean): ✅
    *   [all()](https://hl7.org/fhirpath/2025Jan/#allcriteria--expression--boolean): ✅
    *   [allTrue()](https://hl7.org/fhirpath/2025Jan/#alltrue--boolean): ✅
    *   [anyTrue()](https://hl7.org/fhirpath/2025Jan/#anytrue--boolean): ✅
    *   [allFalse()](https://hl7.org/fhirpath/2025Jan/#allfalse--boolean): ✅
    *   [anyFalse()](https://hl7.org/fhirpath/2025Jan/#anyfalse--boolean): ✅
    *   [subsetOf()](https://hl7.org/fhirpath/2025Jan/#subsetofother--collection--boolean): ✅
    *   [supersetOf()](https://hl7.org/fhirpath/2025Jan/#supersetofother--collection--boolean): ✅
    *   [count()](https://hl7.org/fhirpath/2025Jan/#count--integer): ✅
    *   [distinct()](https://hl7.org/fhirpath/2025Jan/#distinct--collection): ✅
    *   [isDistinct()](https://hl7.org/fhirpath/2025Jan/#isdistinct--boolean): ✅
*   [Filtering and Projection](https://hl7.org/fhirpath/2025Jan/#filtering-and-projection)
    *   [where()](https://hl7.org/fhirpath/2025Jan/#wherecriteria--expression--collection): ✅
    *   [select()](https://hl7.org/fhirpath/2025Jan/#selectprojection-expression--collection): ✅
    *   [sort()](https://hl7.org/fhirpath/2025Jan/#sortkeyselector-expression-asc--desc----collection) (STU): ✅ (Sort with optional key selector)
    *   [repeat()](https://hl7.org/fhirpath/2025Jan/#repeatprojection-expression--collection): ✅ (With cycle detection)
    *   [repeatAll()](https://hl7.org/fhirpath/2025Jan/#repeatallprojection-expression--collection) (STU): ✅
    *   [ofType()](https://hl7.org/fhirpath/2025Jan/#oftypetype--type-specifier--collection): ✅ (Full namespace qualification support)
    *   [coalesce()](https://hl7.org/fhirpath/2025Jan/#coalescevalue--collection----collection) (STU): ✅
*   [Subsetting](https://hl7.org/fhirpath/2025Jan/#subsetting)
    *   [Indexer `[]`](https://hl7.org/fhirpath/2025Jan/#-index--integer---collection): ✅
    *   [single()](https://hl7.org/fhirpath/2025Jan/#single--collection): ✅
    *   [first()](https://hl7.org/fhirpath/2025Jan/#first--collection): ✅
    *   [last()](https://hl7.org/fhirpath/2025Jan/#last--collection): ✅
    *   [tail()](https://hl7.org/fhirpath/2025Jan/#tail--collection): ✅
    *   [skip()](https://hl7.org/fhirpath/2025Jan/#skipnum--integer--collection): ✅
    *   [take()](https://hl7.org/fhirpath/2025Jan/#takenum--integer--collection): ✅
    *   [intersect()](https://hl7.org/fhirpath/2025Jan/#intersectother-collection--collection): ✅
    *   [exclude()](https://hl7.org/fhirpath/2025Jan/#excludeother-collection--collection): ✅
*   [Combining](https://hl7.org/fhirpath/2025Jan/#combining)
    *   [union()](https://hl7.org/fhirpath/2025Jan/#unionother--collection): ✅
    *   [combine()](https://hl7.org/fhirpath/2025Jan/#combineother--collection--collection): ✅ (Including optional `preserveOrder` parameter)
*   [Conversion](https://hl7.org/fhirpath/2025Jan/#conversion)
    *   [Implicit Conversions](https://hl7.org/fhirpath/2025Jan/#conversion): ✅ (Integer/Decimal)
    *   [iif()](https://hl7.org/fhirpath/2025Jan/#iifcriterion-expression-true-result-collection--otherwise-result-collection--collection): ✅
    *   [toBoolean()](https://hl7.org/fhirpath/2025Jan/#toboolean--boolean): ✅
    *   [convertsToBoolean()](https://hl7.org/fhirpath/2025Jan/#convertstoboolean--boolean): ✅
    *   [toInteger()](https://hl7.org/fhirpath/2025Jan/#tointeger--integer): ✅
    *   [convertsToInteger()](https://hl7.org/fhirpath/2025Jan/#convertstointeger--boolean): ✅
    *   [toLong()](https://hl7.org/fhirpath/2025Jan/#tolong--long) (STU): ✅
    *   [convertsToLong()](https://hl7.org/fhirpath/2025Jan/#convertstolong--boolean) (STU): ✅
    *   [toDate()](https://hl7.org/fhirpath/2025Jan/#todate--date): ✅ (Including optional `format` parameter)
    *   [convertsToDate()](https://hl7.org/fhirpath/2025Jan/#convertstodate--boolean): ✅
    *   [toDateTime()](https://hl7.org/fhirpath/2025Jan/#todatetime--datetime): ✅ (Including optional `format` parameter)
    *   [convertsToDateTime()](https://hl7.org/fhirpath/2025Jan/#convertstodatetime--boolean): ✅
    *   [toDecimal()](https://hl7.org/fhirpath/2025Jan/#todecimal--decimal): ✅
    *   [convertsToDecimal()](https://hl7.org/fhirpath/2025Jan/#convertstodecimal--boolean): ✅
    *   [toQuantity()](https://hl7.org/fhirpath/2025Jan/#toquantityunit--string--quantity): 🟡 (Basic types, no unit conversion)
    *   [convertsToQuantity()](https://hl7.org/fhirpath/2025Jan/#convertstoquantityunit--string--boolean): 🟡 (Basic types, no unit conversion)
    *   [toString()](https://hl7.org/fhirpath/2025Jan/#tostring--string): ✅ (Including optional `format` parameter)
    *   [convertsToString()](https://hl7.org/fhirpath/2025Jan/#convertstostring--string): ✅
    *   [toTime()](https://hl7.org/fhirpath/2025Jan/#totime--time): ✅
    *   [convertsToTime()](https://hl7.org/fhirpath/2025Jan/#convertstotime--boolean): ✅
*   [Date Conversion Functions](https://hl7.org/fhirpath/2025Jan/#date-conversion-functions) (STU)
    *   Date/DateTime/Time string format codes (`yyyy`, `MM`, `dd`, etc.): ✅
*   [String Manipulation](https://hl7.org/fhirpath/2025Jan/#string-manipulation)
    *   [indexOf()](https://hl7.org/fhirpath/2025Jan/#indexofsubstring--string--integer): ✅
    *   [lastIndexOf()](https://hl7.org/fhirpath/2025Jan/#lastindexofsubstring--string--integer) (STU): ✅
    *   [substring()](https://hl7.org/fhirpath/2025Jan/#substringstart--integer--length--integer--string): ✅
    *   [startsWith()](https://hl7.org/fhirpath/2025Jan/#startswithprefix--string--boolean): ✅
    *   [endsWith()](https://hl7.org/fhirpath/2025Jan/#endswithsuffix--string--boolean): ✅
    *   [contains()](https://hl7.org/fhirpath/2025Jan/#containssubstring--string--boolean): ✅
    *   [upper()](https://hl7.org/fhirpath/2025Jan/#upper--string): ✅
    *   [lower()](https://hl7.org/fhirpath/2025Jan/#lower--string): ✅
    *   [replace()](https://hl7.org/fhirpath/2025Jan/#replacepattern--string-substitution--string--string): ✅
    *   [matches()](https://hl7.org/fhirpath/2025Jan/#matchesregex--string--boolean): ✅ (Including optional `flags` parameter: `s`, `m`, `i`, `x`). Caps the compiled pattern at 1 MiB, see [Regular Expression Size Limit](#regular-expression-size-limit).
    *   [matchesFull()](https://hl7.org/fhirpath/2025Jan/#matchesfullregex--string--boolean) (STU): ✅ (Including optional `flags` parameter). Caps the compiled pattern at 1 MiB, see [Regular Expression Size Limit](#regular-expression-size-limit).
    *   [replaceMatches()](https://hl7.org/fhirpath/2025Jan/#replacematchesregex--string-substitution-string--string): ✅ (Including optional `flags` parameter). Caps the compiled pattern at 1 MiB, see [Regular Expression Size Limit](#regular-expression-size-limit).
    *   [length()](https://hl7.org/fhirpath/2025Jan/#length--integer): ✅
    *   [toChars()](https://hl7.org/fhirpath/2025Jan/#tochars--collection): ✅
    *   [encode()](https://hl7.org/fhirpath/2025Jan/#encodeformat--string--string): ✅
    *   [decode()](https://hl7.org/fhirpath/2025Jan/#decodeformat--string--string): ✅
*   [Additional String Functions](https://hl7.org/fhirpath/2025Jan/#additional-string-functions) (STU): ✅
    *   [escape()](https://hl7.org/fhirpath/2025Jan/#escapetarget--string--string): ✅ (html, json targets)
    *   [unescape()](https://hl7.org/fhirpath/2025Jan/#unescapetarget--string--string): ✅ (html, json targets)
    *   [split()](https://hl7.org/fhirpath/2025Jan/#splitseparator--string--collection): ✅
    *   [join()](https://hl7.org/fhirpath/2025Jan/#joinseparator--string--string): ✅
    *   [trim()](https://hl7.org/fhirpath/2025Jan/#trim--string): ✅
*   [Math](https://hl7.org/fhirpath/2025Jan/#math) (STU): ✅
    *   [round()](https://hl7.org/fhirpath/2025Jan/#round-precision--integer--decimal): ✅
    *   [sqrt()](https://hl7.org/fhirpath/2025Jan/#sqrt--decimal): ✅
    *   [abs()](https://hl7.org/fhirpath/2025Jan/#abs--decimal): ✅
    *   [ceiling()](https://hl7.org/fhirpath/2025Jan/#ceiling--decimal): ✅
    *   [exp()](https://hl7.org/fhirpath/2025Jan/#exp--decimal): ✅
    *   [floor()](https://hl7.org/fhirpath/2025Jan/#floor--decimal): ✅
    *   [ln()](https://hl7.org/fhirpath/2025Jan/#ln--decimal): ✅
    *   [log()](https://hl7.org/fhirpath/2025Jan/#log-base--decimal--decimal): ✅
    *   [power()](https://hl7.org/fhirpath/2025Jan/#power-exponent--decimal--decimal): ✅
    *   [truncate()](https://hl7.org/fhirpath/2025Jan/#truncate--decimal): ✅
*   [Tree Navigation](https://hl7.org/fhirpath/2025Jan/#tree-navigation)
    *   [children()](https://hl7.org/fhirpath/2025Jan/#children--collection): ✅
    *   [descendants()](https://hl7.org/fhirpath/2025Jan/#descendants--collection): ✅ 
    *   [extension()](https://hl7.org/fhirpath/2025Jan/#extensionurl--url-string--collection): ✅ (Full support for object and primitive extensions with variable resolution)
*   [Utility Functions](https://hl7.org/fhirpath/2025Jan/#utility-functions)
    *   [trace()](https://hl7.org/fhirpath/2025Jan/#tracename--string--projection-expression--collection): ✅ (With projection support)
    *   [now()](https://hl7.org/fhirpath/2025Jan/#now--datetime): ✅
    *   [timeOfDay()](https://hl7.org/fhirpath/2025Jan/#timeofday--time): ✅
    *   [today()](https://hl7.org/fhirpath/2025Jan/#today--date): ✅
    *   [defineVariable()](https://hl7.org/fhirpath/2025Jan/#definevariablename-string--expr-expression) (STU): ✅
    *   [lowBoundary()](https://hl7.org/fhirpath/2025Jan/#lowboundaryprecision-integer-decimal--date--datetime--time) (STU): ✅ (Full support for Decimal, Date, DateTime, and Time)
    *   [highBoundary()](https://hl7.org/fhirpath/2025Jan/#highboundaryprecision-integer-decimal--date--datetime--time) (STU): ✅ (Full support for Decimal, Date, DateTime, and Time)
    *   [precision()](https://hl7.org/fhirpath/2025Jan/#precision--integer) (STU): ✅ (See [limitation for decimal trailing zeros](PRECISION_LIMITATION.md))
*   [Date/DateTime/Time Component Extraction](https://hl7.org/fhirpath/2025Jan/#extract-datedatetimetime-components) (STU): ✅ (All component functions implemented: yearOf, monthOf, dayOf, hourOf, minuteOf, secondOf, millisecondOf)
*   [Date and Time Interval Functions](https://hl7.org/fhirpath/2025Jan/#date-and-time-interval-functions) (STU)
    *   [duration()](https://hl7.org/fhirpath/2025Jan/#durationvalue-date--datetime--time-precision-identifier-integer): ✅
    *   [difference()](https://hl7.org/fhirpath/2025Jan/#differencevalue-date--datetime--time-precision-identifier-integer): ✅

### Regular Expression Size Limit

The `matches()`, `matchesFull()`, and `replaceMatches()` functions compile the caller's pattern with the Rust `regex` crate and cap the compiled program at 1 MiB (1,048,576 bytes), one tenth of the crate's 10 MiB default. The evaluator also caps the lazy DFA cache at 1 MiB. A pattern whose compiled program goes over the cap never runs, and the evaluator returns this error.

```text
Invalid Regex: regular expression compiles to more than 1048576 bytes; use a simpler pattern, for example ASCII classes such as [A-Za-z0-9] in place of \w or \d, or shorter counted repetitions
```

On `fhirpath-server` the same failure comes back as an HTTP 422 `OperationOutcome`.

A Unicode class such as `\w`, `\d`, `\s`, `\p{L}`, or `.` compiles to tens of kilobytes. A counted repetition multiplies that size, so even a short pattern can go over the cap. The patterns below compile under the crate's 10 MiB default, and the 1 MiB cap refuses them.

| Refused pattern | ASCII rewrite that compiles |
|-----------------|-----------------------------|
| `\w{1,100}` | `[A-Za-z0-9_]{1,100}` |
| `\d{1,100}` | `[0-9]{1,100}` |
| `\s{1,100}` | `[ \t\r\n]{1,100}` |
| `\p{L}{1,50}` | `[A-Za-z]{1,50}` for Latin text |
| `^\w{1,64}$` | `^[A-Za-z0-9_]{1,64}$` |

Rewrite each Unicode class as the ASCII class that matches the characters you expect. A wide match such as `.{1,2000}` has no ASCII shorthand, so lower the repetition count or bound the match with an explicit ASCII class.

The cap applies wherever these three functions run. That covers `fhirpath-cli` and `fhirpath-server`, and it covers the same functions inside `hfs` and `sof-server` during search parameter extraction, FHIRPath Patch, validator invariants, SQL on FHIR ViewDefinitions, and subscription filters.

### [Operations](https://hl7.org/fhirpath/2025Jan/#operations)
    
*   [Equality](https://hl7.org/fhirpath/2025Jan/#equality)
    *   [`=` (Equals)](https://hl7.org/fhirpath/2025Jan/#-equals): ✅ (Full support for all types including dates and quantities)
    *   [`~` (Equivalent)](https://hl7.org/fhirpath/2025Jan/#-equivalent): ✅ (Full equivalence checking)
    *   [`!=` (Not Equals)](https://hl7.org/fhirpath/2025Jan/#-not-equals): ✅
    *   [`!~` (Not Equivalent)](https://hl7.org/fhirpath/2025Jan/#-not-equivalent): ✅
*   [Comparison](https://hl7.org/fhirpath/2025Jan/#comparison)
    *   [`>` (Greater Than)](https://hl7.org/fhirpath/2025Jan/#-greater-than): ✅ (Full support including dates and numeric types)
    *   [`<` (Less Than)](https://hl7.org/fhirpath/2025Jan/#-less-than): ✅ (Full support including dates and numeric types)
    *   [`<=` (Less or Equal)](https://hl7.org/fhirpath/2025Jan/#-less-or-equal): ✅ (Full support including dates and numeric types)
    *   [`>=` (Greater or Equal)](https://hl7.org/fhirpath/2025Jan/#-greater-or-equal): ✅ (Full support including dates and numeric types)
*   [Types](https://hl7.org/fhirpath/2025Jan/#types)
    *   [`is`](https://hl7.org/fhirpath/2025Jan/#is-type-specifier): ✅ (Full namespace qualification and FHIR type hierarchy support)
    *   [`as`](https://hl7.org/fhirpath/2025Jan/#as-type-specifier): ✅ (Full namespace qualification and type casting support)
*   [Collections](https://hl7.org/fhirpath/2025Jan/#collections-1)
    *   [`|` (Union)](https://hl7.org/fhirpath/2025Jan/#-union-collections): ✅
    *   [`in` (Membership)](https://hl7.org/fhirpath/2025Jan/#in-membership): ✅
    *   [`contains` (Containership)](https://hl7.org/fhirpath/2025Jan/#contains-containership): ✅
    *   [Collection Navigation](https://hl7.org/fhirpath/2025Jan/#path-selection): ✅ (Full polymorphic access and choice element support)
*   [Boolean Logic](https://hl7.org/fhirpath/2025Jan/#boolean-logic)
    *   [`and`](https://hl7.org/fhirpath/2025Jan/#and): ✅
    *   [`or`](https://hl7.org/fhirpath/2025Jan/#or): ✅
    *   [`xor`](https://hl7.org/fhirpath/2025Jan/#xor): ✅
    *   [`implies`](https://hl7.org/fhirpath/2025Jan/#implies): ✅
    *   [`not()`](https://hl7.org/fhirpath/2025Jan/#not--boolean): ✅
*   [Math](https://hl7.org/fhirpath/2025Jan/#math-1)
    *   [`*` (Multiplication)](https://hl7.org/fhirpath/2025Jan/#-multiplication): ✅
    *   [`/` (Division)](https://hl7.org/fhirpath/2025Jan/#-division): ✅
    *   [`+` (Addition)](https://hl7.org/fhirpath/2025Jan/#-addition): ✅ (Numeric, String)
    *   [`-` (Subtraction)](https://hl7.org/fhirpath/2025Jan/#--subtraction): ✅
    *   [`div` (Integer Division)](https://hl7.org/fhirpath/2025Jan/#div): ✅ (Numeric)
    *   [`mod` (Modulo)](https://hl7.org/fhirpath/2025Jan/#mod): ✅ (Numeric)
    *   [`&` (String Concatenation)](https://hl7.org/fhirpath/2025Jan/#-string-concatenation): ✅
*   [Date/Time Arithmetic](https://hl7.org/fhirpath/2025Jan/#datetime-arithmetic): ✅ (Full arithmetic support with timezone and precision handling)
*   [Unary Operators (`+` and `-`)](https://hl7.org/fhirpath/2025Jan/#unary-operators--and--): ✅
*   [Operator Precedence](https://hl7.org/fhirpath/2025Jan/#operator-precedence): ✅
    
### [Instance Selector](https://hl7.org/fhirpath/2025Jan/#instance-selector) (STU)

*   Object creation syntax (`typename { element : value, ... }`): ✅

### [Aggregates](https://hl7.org/fhirpath/2025Jan/#aggregates)

*   [aggregate()](https://hl7.org/fhirpath/2025Jan/#aggregateaggregator--expression--init--value--value) (STU): ✅ (Full accumulator support)
*   [sum()](https://hl7.org/fhirpath/2025Jan/#sum--integer--long--decimal--quantity) (STU): ✅
*   [min()](https://hl7.org/fhirpath/2025Jan/#min--integer--long--decimal--quantity--date--datetime--time--string) (STU): ✅
*   [max()](https://hl7.org/fhirpath/2025Jan/#max--integer--long--decimal--quantity--date--datetime--time--string) (STU): ✅
*   [avg()](https://hl7.org/fhirpath/2025Jan/#avg--decimal--quantity) (STU): ✅

### [Lexical Elements](https://hl7.org/fhirpath/2025Jan/#lexical-elements)

*   [Lexical Elements](https://hl7.org/fhirpath/2025Jan/#lexical-elements): ✅ (Handled by parser)
*   [Comments](https://hl7.org/fhirpath/2025Jan/#comments): ✅ (Both single-line `//` and multi-line `/* */` comments)
    
### [Environment Variables](https://hl7.org/fhirpath/2025Jan/#environment-variables)
    
*   [`%variable`](https://hl7.org/fhirpath/2025Jan/#environment-variables): ✅ (Full variable resolution including built-in constants)
*   [`%context`](https://hl7.org/fhirpath/2025Jan/#environment-variables): ✅ (Full context support with $this, $index, $total)
    
### [Types and Reflection](https://hl7.org/fhirpath/2025Jan/#types-and-reflection)
    
*   [Models](https://hl7.org/fhirpath/2025Jan/#models): ✅ (Full namespace qualification and FHIR type hierarchy support)
*   [Reflection (`type()`)](https://hl7.org/fhirpath/2025Jan/#reflection) (STU): ✅ (Enhanced with namespace support and type hierarchy)
    
### [Type Safety and Strict Evaluation](https://hl7.org/fhirpath/2025Jan/#type-safety-and-strict-evaluation)
    
*   [Type Safety / Strict Evaluation](https://hl7.org/fhirpath/2025Jan/#type-safety-and-strict-evaluation): ✅ (Configurable strict mode with proper error handling)

### [FHIR-Specific Functions](https://build.fhir.org/fhirpath.html#functions)

These functions extend the base FHIRPath specification with FHIR-specific capabilities.

*   [Additional Functions](https://build.fhir.org/fhirpath.html#functions)
    *   [extension()](https://build.fhir.org/fhirpath.html#functions): ✅ (Full support with variable URL resolution)
    *   [hasValue()](https://build.fhir.org/fhirpath.html#functions): ✅ (Tests if primitive has actual value beyond extensions)
    *   [getValue()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented
    *   [resolve()](https://build.fhir.org/fhirpath.html#functions): ✅ (In-scope resolution: contained resources and resources in the evaluation context; returns a typed stub for unresolved `Type/id` references. An absolute reference resolves only when it equals a full URL the context knows (a Bundle entry's `fullUrl`, set with `EvaluationContext::set_resolution_full_urls`) or lies under the server's own base URL (`EvaluationContext::set_local_base_url`); an absolute reference to another server never picks a local resource and gets only the typed stub ([#3214](https://github.com/HeliosSoftware/hfs/issues/3214)). The engine itself does no I/O. When HFS runs a SQL-on-FHIR view in process, references to stored resources are resolved too: `helios-persistence` reads them from the tenant's storage before evaluation and adds them to the evaluation context ([#167](https://github.com/HeliosSoftware/hfs/issues/167)). `fhirpath-cli` and `fhirpath-server` resolve in scope only.)
    *   [ofType()](https://build.fhir.org/fhirpath.html#functions): ✅ (Full FHIR type support)
    *   [elementDefinition()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented
    *   [slice()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented
    *   [checkModifiers()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented
    *   [conformsTo()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented (Requires profile validation)
    *   [memberOf()](https://build.fhir.org/fhirpath.html#functions): ✅ (Via %terminologies integration)
    *   [subsumes()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented (Function form; %terminologies.subsumes available)
    *   [subsumedBy()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented
    *   [htmlChecks()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented (XHTML narrative validation)
    *   [comparable()](https://build.fhir.org/fhirpath.html#functions): ✅ (UCUM unit comparison)
    *   [weight()](https://build.fhir.org/fhirpath.html#functions): ❌ Not Implemented

*   [Type Factory (%factory)](https://build.fhir.org/fhirpath.html#factory)
    *   %factory.{primitive}(): ❌ Not Implemented
    *   %factory.Extension(): ❌ Not Implemented
    *   %factory.Identifier(): ❌ Not Implemented
    *   %factory.HumanName(): ❌ Not Implemented
    *   %factory.ContactPoint(): ❌ Not Implemented
    *   %factory.Address(): ❌ Not Implemented
    *   %factory.Quantity(): ❌ Not Implemented
    *   %factory.Coding(): ❌ Not Implemented
    *   %factory.CodeableConcept(): ❌ Not Implemented
    *   %factory.create(): ❌ Not Implemented
    *   %factory.withExtension(): ❌ Not Implemented
    *   %factory.withProperty(): ❌ Not Implemented

*   [Server API (%server)](https://build.fhir.org/fhirpath.html#srvr-api)
    *   %server.at(): ❌ Not Implemented
    *   %server.read(): ❌ Not Implemented
    *   %server.create(): ❌ Not Implemented
    *   %server.update(): ❌ Not Implemented
    *   %server.delete(): ❌ Not Implemented
    *   %server.patch(): ❌ Not Implemented
    *   %server.search(): ❌ Not Implemented
    *   %server.capabilities(): ❌ Not Implemented
    *   %server.validate(): ❌ Not Implemented
    *   %server.transform(): ❌ Not Implemented
    *   %server.everything(): ❌ Not Implemented
    *   %server.apply(): ❌ Not Implemented

## Architecture

### Overview

This FHIRPath implementation is built using a modular architecture with clear separation of concerns:

- **Parser** (`parser.rs`): Converts FHIRPath expressions into an Abstract Syntax Tree (AST)
- **Evaluator** (`evaluator.rs`): Evaluates AST nodes against FHIR resources with context management
- **Type System** (`fhir_type_hierarchy.rs`): Manages FHIR and System type hierarchies with version-aware resource type checking
- **Function Modules**: Specialized modules for individual FHIRPath functions and operations

### FHIR Version Support

The implementation supports multiple FHIR versions (R4, R4B, R5, R6) through:

- **Feature flags**: Each FHIR version is enabled via Cargo features
- **Version-aware type checking**: Resource type validation uses the appropriate FHIR version's Resource enum
- **Dynamic resource type discovery**: The `FhirResourceTypeProvider` trait automatically extracts resource types from generated Resource enums

### Evaluation Context

The `EvaluationContext` provides the runtime environment for FHIRPath evaluation:

```rust
use helios_fhirpath::evaluator::EvaluationContext;
use helios_fhir::FhirVersion;

// Create context with explicit FHIR version
let context = EvaluationContext::new_empty(FhirVersion::R4);

// Create context with resources (version auto-detected)
let context = EvaluationContext::new(fhir_resources);

// Create context with specific version and resources
let context = EvaluationContext::new_with_version(fhir_resources, FhirVersion::R5);
```

The context includes:
- **FHIR Version**: Used for version-specific type checking and resource validation
- **Resources**: Available FHIR resources for evaluation
- **Variables**: Environment variables (including `$this`, `$index`, `$total`)
- **Configuration**: Strict mode, ordered function checking, etc.
- **Unresolved-identifier policy**: What to do with a leading identifier that is neither a known type nor an element of the context resource

#### Leading type identifiers

A path such as `Patient.name` starts with a type identifier. The evaluator resolves it as follows:

| Leading identifier | Result |
|---|---|
| The context resource's own type (`Patient` on a Patient) | Resolves |
| An abstract base the resource conforms to (`Resource`, `DomainResource`) | Resolves |
| A known type that is not the context type (`Patient` on an Observation) | Empty, silently (required for union type-dispatch such as `Patient.name.family \| Observation.code.text`) |
| Neither a known type nor an element of the context (`Bogus`) | Diagnosed according to the policy |

The diagnosis is controlled by `EvaluationContext::set_unresolved_identifier_policy`:

```rust
use helios_fhirpath::{EvaluationContext, evaluator::UnresolvedIdentifierPolicy};

let mut context = EvaluationContext::new(fhir_resources);
context.set_unresolved_identifier_policy(UnresolvedIdentifierPolicy::Error);
```

- `Ignore`: evaluate to an empty collection, as before.
- `Warn` (default): evaluate to an empty collection and log a `tracing::warn!`, once per identifier and context type.
- `Error`: return an `EvaluationError::SemanticError` naming the identifier and the context type.

`fhirpath-cli` and `fhirpath-server` use `Error`, so a typo fails instead of printing an empty result (exit code 1, HTTP 422 with an OperationOutcome). Search-parameter indexing, validator constraints and compartment filtering keep the default `Warn`, because a single malformed expression must not discard the rest of a union.
- **Variable Scoping**: Parent context support for proper variable scoping in functions like `select()` and `where()`

### Type System and Namespace Resolution

The type system handles both FHIR and System namespaces:

#### FHIR Namespace
- **Primitive types**: `boolean`, `string`, `integer`, `decimal`, `date`, `dateTime`, `time`, etc.
- **Complex types**: `Quantity`, `HumanName`, `CodeableConcept`, `Reference`, etc.
- **Resource types**: Version-specific types like `Patient`, `Observation`, `Condition`, etc.

#### System Namespace  
- **Primitive types**: `Boolean`, `String`, `Integer`, `Decimal`, `Date`, `DateTime`, `Time`, `Quantity`

#### Version-Aware Resource Type Checking

The implementation uses the `FhirResourceTypeProvider` trait to automatically detect resource types for each FHIR version:

```rust
use helios_fhir::FhirVersion;
use helios_fhirpath::evaluator::EvaluationContext;

// Context automatically detects FHIR version from resources
let context = EvaluationContext::new(resources);

// Or specify version explicitly
let context = EvaluationContext::new_with_version(resources, FhirVersion::R4);
```

### Code Generation Integration

The implementation leverages procedural macros to automatically generate type information:

- **FhirPath Macro**: Automatically generates `IntoEvaluationResult` implementations for all FHIR types
- **Resource Type Provider**: Automatically generates `FhirResourceTypeProvider` trait implementations for Resource enums
- **Dynamic Resource Discovery**: Resource type information is extracted at compile time from the actual FHIR specification

This approach ensures that:
- Resource type lists are never hardcoded
- Each FHIR version gets accurate resource type information
- Type information stays in sync with the generated FHIR models

### Function Module Architecture

Each FHIRPath function category is implemented in its own module:

- `aggregate_function.rs`: Implementation of `aggregate()` with accumulator support
- `boolean_functions.rs`: Boolean logic functions (`allTrue`, `anyFalse`, etc.)
- `collection_functions.rs`: Collection manipulation (`where`, `select`, `count`, etc.)
- `collection_navigation.rs`: Navigation functions (`children`, `descendants`)
- `conversion_functions.rs`: Type conversion functions (`toInteger`, `toString`, etc.)
- `date_operation.rs`: Date/time operations and arithmetic
- `extension_function.rs`: FHIR extension access functions
- `polymorphic_access.rs`: Choice element and polymorphic type operations
- `repeat_function.rs`: Implementation of `repeat()` with cycle detection
- `resource_type.rs`: Type checking operations (`is`, `as`, `ofType`)
- `trace_function.rs`: Implementation of `trace()` with projection support
- `type_function.rs`: Type reflection and `type()` function

This modular approach enables:
- Clear separation of concerns by function category
- Independent testing of each function group
- Easy addition of new functions
- Maintainable and organized code structure

## Executables

This crate provides two executable targets for FHIRPath expression evaluation:

### `fhirpath-cli` - Command Line Interface

A feature-rich command-line tool for evaluating FHIRPath expressions against FHIR resources.

#### Installation

```bash
# Install from the workspace root
cargo install --path crates/helios-fhirpath --bin fhirpath-cli

# Or build directly
cargo build --release --bin fhirpath-cli
```

#### Features

- **Expression Evaluation**: Execute FHIRPath expressions against FHIR resources
- **Context Support**: Evaluate expressions with context for scoped evaluation
- **Variables**: Define variables via command line or JSON file
- **Parse Debug**: Generate AST visualizations for expression analysis
- **FHIR Version Support**: Handle resources from any supported FHIR version
- **JSON Output**: Results formatted as JSON for easy processing

#### Command Line Options

```text
-e, --expression <EXPRESSION>      FHIRPath expression to evaluate
-c, --context <CONTEXT>           Context expression to evaluate first
-r, --resource <RESOURCE>         Path to FHIR resource JSON file (use '-' for stdin)
-v, --variables <VARIABLES>       Path to variables JSON file
    --var <KEY=VALUE>            Set a variable directly
-o, --output <OUTPUT>            Output file path (defaults to stdout)
    --parse-debug-tree           Output parse debug tree as JSON
    --parse-debug                Output parse debug info
    --trace                      Enable trace output
    --fhir-version <VERSION>     FHIR version [default: R4]
    --validate                   Validate expression before execution
    --terminology-server <URL>   Terminology server URL
-h, --help                       Print help
```

#### Usage Examples

##### Basic Expression Evaluation
```bash
# Evaluate expression against a resource
fhirpath-cli -e "Patient.name.family" -r patient.json

# Get first given name
fhirpath-cli -e "Patient.name.given.first()" -r patient.json

# Filter telecom by system
fhirpath-cli -e "Patient.telecom.where(system = 'email')" -r patient.json
```

##### Using Context Expressions
```bash
# Evaluate with context
fhirpath-cli -c "Patient.name" -e "given.join(' ')" -r patient.json

# Context with filtering
fhirpath-cli -c "Patient.telecom.where(system = 'phone')" -e "value" -r patient.json
```

##### Working with Variables
```bash
# Variable from command line
fhirpath-cli -e "value > %threshold" -r observation.json --var threshold=5.0

# Multiple variables
fhirpath-cli -e "%system = 'phone' and use = %use" -r patient.json \
  --var system=phone --var use=mobile

# Variables from JSON file
cat > vars.json << EOF
{
  "threshold": 140,
  "unit": "mm[Hg]"
}
EOF
fhirpath-cli -e "value.value > %threshold and value.unit = %unit" \
  -r observation.json -v vars.json
```

##### Parse Debug Features
```bash
# Generate parse debug tree (JSON format)
fhirpath-cli -e "Patient.name.where(use = 'official').given.first()" \
  --parse-debug-tree

# Generate parse debug text
fhirpath-cli -e "Patient.name.given.first() | Patient.name.family" \
  --parse-debug
```

##### Using stdin
```bash
# Resource from stdin
cat patient.json | fhirpath-cli -e "Patient.name.family" -r -

# Pipe from other commands
curl -s https://example.com/fhir/Patient/123 | \
  fhirpath-cli -e "name.family" -r -
```

##### Output Options
```bash
# Output to file
fhirpath-cli -e "Patient.name" -r patient.json -o names.json

# Pretty printed JSON output (default)
fhirpath-cli -e "Patient.identifier" -r patient.json
```

### `fhirpath-server` - HTTP Server

An HTTP server providing FHIRPath expression evaluation via a REST API, compatible with [fhirpath-lab](https://fhirpath-lab.com/). 

#### Installation

```bash
# Install from the workspace root
cargo install --path crates/helios-fhirpath --bin fhirpath-server

# Or build directly
cargo build --release --bin fhirpath-server
```

#### Features

- **FHIRPath Evaluation API**: POST endpoint accepting FHIR Parameters resources
- **Parse Debug Tree**: Generate and return AST visualizations
- **Variable Support**: Pass variables to expressions via Parameters
- **Context Expressions**: Support for context-based evaluation
- **CORS Configuration**: Flexible cross-origin resource sharing
- **Health Check**: Simple health status endpoint
- **fhirpath-lab Compatible**: Full compatibility with the fhirpath-lab tool

#### Configuration

The server can be configured via command-line arguments or environment variables:

| Environment Variable | CLI Argument | Description | Default |
|---------------------|--------------|-------------|---------|
| `FHIRPATH_SERVER_PORT` | `--port` | Server port | `3000` |
| `FHIRPATH_SERVER_HOST` | `--host` | Server host. Any other address than loopback is logged as a warning at startup when `FHIRPATH_SERVER_API_TOKEN` is not set: see [Network placement](#network-placement) | `127.0.0.1` |
| `FHIRPATH_ALLOWED_HOSTS` | `--allowed-hosts` | Host names requests may be addressed to, comma-separated; `*` turns the check off. A request whose `Host` header names another host is refused with `421`, which stops a web page from reaching a loopback-only server through DNS rebinding. Ports are not compared. A request with more than one `Host` header is refused with `400`, whatever this is set to. Empty: checked only when `FHIRPATH_SERVER_HOST` is a loopback address (an IPv4-mapped one such as `::ffff:127.0.0.1` included) or is not an IP address, in which case `fhirpath-server` binds `127.0.0.1`; then only `localhost` and loopback addresses are allowed. Any other bind is not checked. Loopback names stay allowed when names are listed. Behind a reverse proxy that forwards the public `Host` to a loopback-bound `fhirpath-server`, list the public name here. The check alone does not stop a page on another origin from reading answers while `FHIRPATH_CORS_ORIGINS` is `*`: see [Network placement](#network-placement) | (empty) |
| `FHIRPATH_SERVER_API_TOKEN` | `--api-token` | Shared bearer token. When set, every route but `/health` and `/metrics` needs `Authorization: Bearer <token>` and answers `401` without it. Unset or empty leaves every route open. See [Network placement](#network-placement) | none |
| `FHIRPATH_LOG_LEVEL` | `--log-level` | Log level (error/warn/info/debug/trace) | `info` |
| `FHIRPATH_ENABLE_CORS` | `--enable-cors` | Enable CORS | `true` |
| `FHIRPATH_CORS_ORIGINS` | `--cors-origins` | Allowed origins (comma-separated) | `*` |
| `FHIRPATH_CORS_METHODS` | `--cors-methods` | Allowed methods | `GET,POST,OPTIONS` |
| `FHIRPATH_CORS_HEADERS` | `--cors-headers` | Allowed headers | Common headers |
| `FHIRPATH_MAX_BODY_SIZE` | `--max-body-size` | Max request body size in bytes, measured after decompression | `10485760` |
| `FHIRPATH_DEBUG_TRACE` | — | Enable step-by-step debug trace output | `false` |
| `FHIRPATH_TERMINOLOGY_SERVER` | `--terminology-server` | Terminology server base URL (required for `%terminologies` and `memberOf`) | none |
| `FHIRPATH_SERVER_ALLOWED_TERMINOLOGY_SERVERS` | `--allowed-terminology-servers` | Further terminology servers a request's `terminologyServer` parameter may name, comma-separated. Unless `FHIRPATH_SERVER_API_TOKEN` is set the server does not authenticate callers, so a request naming any other server is refused (400) rather than letting callers point it at hosts it can reach | none |
| `FHIRPATH_TERMINOLOGY_TIMEOUT` | — | Terminology request timeout in seconds (`0` disables) | `30` |
| `FHIRPATH_TERMINOLOGY_MAX_RESPONSE_BYTES` | — | Largest terminology response body read, in bytes after decompression; a larger one fails the lookup (`0` disables) | `67108864` |
| `FHIRPATH_TERMINOLOGY_MAX_CALLS` | — | Max remote terminology server calls per evaluation: each distinct lookup, plus each identical lookup re-sent after a transient failure; a rate-limited answer (429, or 503 with `Retry-After`) is held, after the client's own back-off, until the server's retry time (default 1 s, at most 60 s); cache hits do not count (`0` disables) | `1000` |
| `FHIRPATH_MAX_EVALUATION_STEPS` | — | Max work of one evaluation, in steps: one per evaluated sub-expression (so one or more per item a function such as `select()`, `where()` or `repeat()` iterates) plus one per item of each collection produced. Past it the evaluation fails with an error naming this variable (`0` disables) | `100000000` |
| `FHIRPATH_MAX_EVALUATION_BYTES` | — | Max memory one evaluation may hold at once, in estimated bytes: its intermediate results that are alive together (the base and arguments of a call, the collection a function is building, `$total`). An object item is a full copy, so a collection of resources is counted by its size and not by its item count. The input resources and the variables of the context are not counted, and the process uses somewhat more than the estimate. Past it the evaluation fails with an error naming this variable (`0` disables). Read by the evaluator itself, so it applies to every FHIRPath caller in the process | `536870912` (512 MiB) |

Two limits are fixed and not configurable: an expression cannot build a string longer than 8 MiB (a string read from the data is passed through whatever its size), and no collection may hold more than 1,000,000 items, whether they come from the data or from the expression. Past either one the evaluation fails with an error naming the limit. The item limit does not bound memory, because an item can be a whole resource; `FHIRPATH_MAX_EVALUATION_BYTES` does.

Two limits are fixed and not configurable: an expression cannot build a string longer than 8 MiB (a string read from the data is passed through whatever its size), and no collection may hold more than 1,000,000 items, whether they come from the data or from the expression. Past either one the evaluation fails with an error naming the limit.

A library caller can also bound evaluations by time.
`helios_fhirpath::with_evaluation_deadline(Some(instant), || ...)` sets a
deadline for the evaluations the closure runs on the calling thread. An
evaluation still running when the deadline has passed ends with
`EvaluationError::DeadlineExceeded`. The clock is read every few hundred steps,
so one long step can run past the deadline. No deadline is set by default, and
no environment variable sets one. The HFS validator uses it for
`HFS_VALIDATION_CONSTRAINT_BUDGET_MS`.

#### Network placement

Unless `FHIRPATH_SERVER_API_TOKEN` is set, `fhirpath-server` authenticates no
caller. Any peer that can reach the listener can evaluate expressions and use
the configured terminology server. Run it on a private network, behind a proxy
that authenticates callers, or with `FHIRPATH_SERVER_API_TOKEN`, unless it is
meant to be open.

- The default bind is `127.0.0.1`. The container image binds `0.0.0.0`.
- On any address that is not loopback, `fhirpath-server` logs a warning at
  startup, unless `FHIRPATH_SERVER_API_TOKEN` is set.
- On a loopback bind, a request whose `Host` header names anything but
  `localhost` or a loopback address is refused with `421`. This stops a web
  page from reaching the server through DNS rebinding. `FHIRPATH_ALLOWED_HOSTS`
  lists further names, and `*` turns the check off. Any other bind is not
  checked until names are listed.
- A request with more than one `Host` header is refused with `400`, on any
  bind and whatever `FHIRPATH_ALLOWED_HOSTS` is set to.
- The `Host` check alone does not stop cross-origin reads. `FHIRPATH_CORS_ORIGINS`
  defaults to `*`, so a page on any origin can call the server and read the
  answer without a rebind. Set `FHIRPATH_CORS_ORIGINS` to the origins that need
  access to close that.

`FHIRPATH_SERVER_API_TOKEN` (or `--api-token`) sets one shared secret. When it
is set, every route but `/health` and `/metrics` needs
`Authorization: Bearer <token>`; without it, or with a wrong one, the answer is
`401` with `WWW-Authenticate: Bearer` and an OperationOutcome (issue code
`login`). CORS preflights are still answered. `/metrics` stays open for
Prometheus scrapers, as on the other Helios servers; it reports only
process-level counters. Unset or empty, every route is open as before. The
token is compared in constant time and never logged. A client such as
fhirpath-lab has to send the header itself.

#### HTTP Compression

Request bodies sent with `Content-Encoding: gzip` (or `deflate`, `br`, `zstd`)
are decompressed transparently before parsing; unsupported encodings are
rejected with `415 Unsupported Media Type`. Responses are compressed when the
client advertises support via `Accept-Encoding`, with `Content-Encoding` and
`Vary: Accept-Encoding` set. Because `FHIRPATH_MAX_BODY_SIZE` is enforced on the
decompressed body, a small highly-compressed payload cannot bypass the limit.

#### Starting the Server

```bash
# Start with defaults
fhirpath-server

# Custom port and host
fhirpath-server --port 8080 --host 0.0.0.0

# With environment variables
FHIRPATH_SERVER_PORT=8080 FHIRPATH_LOG_LEVEL=debug fhirpath-server

# Production configuration
fhirpath-server \
  --host 0.0.0.0 \
  --port 8080 \
  --log-level warn \
  --cors-origins "https://fhirpath-lab.com,https://dev.fhirpath-lab.com,https://fhirpath-lab.azurewebsites.net,https://fhirpath-lab-dev.azurewebsites.net/,http://localhost:3000"
```

#### API Endpoints

##### POST / - Evaluate FHIRPath Expression

Accepts a FHIR Parameters resource and returns evaluation results. Auto-detects the FHIR version from the resource.

##### POST /r4, /r4b, /r5, /r6 - Version-Specific Evaluation

Forces evaluation with a specific FHIR version (if compiled with the corresponding feature). Useful when you want to ensure your resource is processed with a specific FHIR version, overriding auto-detection.

**Request Body** (FHIR Parameters):
```json
{
  "resourceType": "Parameters",
  "parameter": [
    {
      "name": "expression",
      "valueString": "Patient.name.given.first()"
    },
    {
      "name": "resource",
      "resource": {
        "resourceType": "Patient",
        "name": [{
          "given": ["John", "James"],
          "family": "Doe"
        }]
      }
    }
  ]
}
```

**Response** (FHIR Parameters):
```json
{
  "resourceType": "Parameters",
  "id": "fhirpath",
  "parameter": [
    {
      "name": "parameters",
      "part": [
        {
          "name": "evaluator",
          "valueString": "Helios FHIRPath-0.1.0"
        },
        {
          "name": "expression",
          "valueString": "Patient.name.given.first()"
        },
        {
          "name": "resource",
          "resource": { "...": "..." }
        }
      ]
    },
    {
      "name": "result",
      "valueString": "Resource",
      "part": [
        {
          "name": "string",
          "valueString": "John"
        }
      ]
    }
  ]
}
```

**Supported Input Parameters**:
- `expression` (required): FHIRPath expression to evaluate
- `context` (optional): Context expression to evaluate first
- `resource` (required): FHIR resource to evaluate against
- `validate` (optional): Whether to validate the expression
- `variables` (optional): Variables to pass to the expression
- `terminologyServer` (optional): Terminology server URL. Accepted only when it is `FHIRPATH_TERMINOLOGY_SERVER` or listed in `FHIRPATH_SERVER_ALLOWED_TERMINOLOGY_SERVERS`; any other value is refused with 400

**Additional Output Parameters** (when `validate` is true):
- `parseDebugTree`: JSON representation of the expression AST (includes `Position` and `Length` for each node)
- `parseDebug`: Text representation of the parse tree
- `expectedReturnType`: Expected return type of the expression

**Additional Output Parameters** (when `FHIRPATH_DEBUG_TRACE=1`):
- `debug-trace`: Step-by-step execution trace showing every intermediate evaluation result. Each step includes the source position, length, function name, and the evaluated result. This is useful for debugging complex expressions in [fhirpath-lab](https://fhirpath-lab.com/). Disabled by default for zero performance overhead.

##### GET /health - Health Check

Returns server health status.

```bash
curl http://localhost:3000/health
```

Response:
```json
{
  "status": "ok",
  "service": "fhirpath-server"
}
```

#### Usage Examples

##### Basic Evaluation
```bash
# Auto-detect FHIR version
curl -X POST http://localhost:3000 \
  -H "Content-Type: application/json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {
        "name": "expression",
        "valueString": "Patient.birthDate"
      },
      {
        "name": "resource",
        "resource": {
          "resourceType": "Patient",
          "birthDate": "1974-12-25"
        }
      }
    ]
  }'

# Force R4 processing
curl -X POST http://localhost:3000/r4 \
  -H "Content-Type: application/json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {
        "name": "expression",
        "valueString": "Patient.birthDate"
      },
      {
        "name": "resource",
        "resource": {
          "resourceType": "Patient",
          "birthDate": "1974-12-25"
        }
      }
    ]
  }'
```

##### With Context and Variables
```bash
curl -X POST http://localhost:3000 \
  -H "Content-Type: application/json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {
        "name": "context",
        "valueString": "Observation.component"
      },
      {
        "name": "expression",
        "valueString": "value > %threshold"
      },
      {
        "name": "variables",
        "part": [
          {
            "name": "threshold",
            "valueString": "140"
          }
        ]
      },
      {
        "name": "resource",
        "resource": {
          "resourceType": "Observation",
          "component": [
            {"valueQuantity": {"value": 150}},
            {"valueQuantity": {"value": 130}}
          ]
        }
      }
    ]
  }'
```

##### With Parse Debug
```bash
curl -X POST http://localhost:3000 \
  -H "Content-Type: application/json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {
        "name": "expression",
        "valueString": "Patient.name.given.first() | Patient.name.family"
      },
      {
        "name": "validate",
        "valueBoolean": true
      },
      {
        "name": "resource",
        "resource": {
          "resourceType": "Patient",
          "name": [{"given": ["John"], "family": "Doe"}]
        }
      }
    ]
  }'
```

#### Integration with fhirpath-lab

The server is compatible with [fhirpath-lab](https://fhirpath-lab.com/). To use your local server with fhirpath-lab:

1. Start the server with CORS enabled for fhirpath-lab domains:
   ```bash
   fhirpath-server --cors-origins "https://fhirpath-lab.com,http://localhost:3000"
   ```

2. In fhirpath-lab, configure the custom server URL to point to your local instance

3. The server will properly handle all fhirpath-lab requests including parse debug tree generation

## Performance

This implementation is designed for high performance FHIRPath expression evaluation. We use [Criterion.rs](https://github.com/bheisler/criterion.rs) for comprehensive performance benchmarking across all major components.

### Running Benchmarks

To run all benchmarks:
```bash
cargo bench
```

To run specific benchmark suites:
```bash
# Parser benchmarks only
cargo bench --bench parser_benches

# Evaluator benchmarks only  
cargo bench --bench evaluator_benches

# CLI benchmarks only
cargo bench --bench cli_benches

# Server benchmarks only
cargo bench --bench server_benches
```

Benchmark results are saved in `target/criterion/` with HTML reports for detailed analysis.

### Benchmark Categories

#### Parser Benchmarks (`parser_benches`)
- **Simple expressions**: Basic paths, literals, and indexed access
- **Function calls**: Single functions, chained functions, nested calls
- **Operators**: Arithmetic, comparison, boolean logic, unions
- **Complex expressions**: Filters, type checking, extensions, aggregates
- **Large expressions**: Many conditions, deep nesting, multiple functions

#### Evaluator Benchmarks (`evaluator_benches`)
- **Navigation**: Simple and nested field access, indexing
- **Collections**: where(), select(), exists(), count(), distinct()
- **String operations**: Concatenation, upper/lower, substring, regex
- **Type operations**: is(), ofType(), as(), type reflection
- **Date/time**: Comparisons, today(), now(), arithmetic
- **Extensions**: URL-based access, typed values
- **Complex expressions**: Multi-step filters, unions, quantity comparisons

#### CLI Benchmarks (`cli_benches`)
- **Simple expressions**: Basic navigation with and without functions
- **Context expressions**: Simple and complex context evaluation
- **Variables**: Inline variables and file-based variables
- **Bundle operations**: Filtering and aggregation on bundles
- **Debug features**: Parse tree generation and validation

#### Server Benchmarks (`server_benches`)
- **Simple requests**: Basic expressions and health checks
- **Complex requests**: Filters, context, and variables
- **Validation**: Parse debug tree generation
- **Large resources**: Bundle processing with many entries
- **Concurrent requests**: Parallel request handling

### Performance Results

The following results are from a typical development machine (results will vary based on hardware):

| Operation | Time (avg) | Description |
|-----------|------------|-------------|
| **Parser** | | |
| Simple path | ~500 ns | `Patient.name` |
| Nested path | ~800 ns | `Patient.name.family` |
| Function call | ~1.2 μs | `Patient.name.first()` |
| Complex filter | ~3.5 μs | `Patient.telecom.where(system = 'phone')` |
| **Evaluator** | | |
| Field access | ~1.5 μs | Navigate to single field |
| Collection filter | ~4.2 μs | Filter telecom by system |
| String operation | ~2.8 μs | Upper case conversion |
| Type check | ~1.8 μs | Check resource type |
| **CLI** | | |
| Simple expression | ~150 μs | Full CLI execution |
| With variables | ~180 μs | Variable resolution |
| Bundle processing | ~450 μs | Process 10 resources |
| **Server** | | |
| Simple request | ~350 μs | Basic expression evaluation |
| Complex request | ~500 μs | With filtering and context |
| Large bundle | ~2.5 ms | Process 50 resources |

### Performance Optimization Tips

1. **Expression Optimization**
   - Use specific paths instead of wildcards when possible
   - Filter early in the expression chain
   - Avoid redundant type checks

2. **Resource Optimization**
   - Keep resource sizes reasonable
   - Use appropriate FHIR version features
   - Consider using context expressions for repeated navigation

3. **Server Optimization**
   - Enable connection pooling for high load
   - Use appropriate log levels in production
   - Configure CORS for specific origins only

4. **Memory Usage**
   - The evaluator uses streaming where possible
   - Large collections are processed lazily
   - Recursive expressions have cycle detection

### Benchmark Methodology

Our benchmarks follow these principles:
- Use realistic FHIR resources and expressions
- Cover both simple and complex scenarios
- Measure end-to-end performance for CLI/server
- Include memory allocation patterns
- Test with various resource sizes
- Verify correctness alongside performance

The benchmark suite is continuously expanded to cover new features and edge cases.

    


