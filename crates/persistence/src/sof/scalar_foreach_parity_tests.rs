//! Differential PostgreSQL parity suite for scalar-prefix `forEach` fusion.
//!
//! Runs a corpus of conformant and non-conformant FHIR resources (missing keys
//! before keyed objects in array intermediates, nested arrays, JSON `null`,
//! scalars, singleton objects, 2-/3-/4-step paths, `ofType(CodeableConcept)`,
//! `first()`/`[N]`, `where(...)`, `unionAll`, nested `forEach`/`forEachOrNull`,
//! `repeat`, and `%rowIndex`) through the real [`PgInDbRunner`] across every
//! execution mode (`plain`, `pinned`, `limit*`, `slice.*`, `export*`,
//! `columnar`, and `native*`) and asserts zero divergence between the fused
//! compiler path and the unfused per-segment reference path on PostgreSQL 16
//! and PostgreSQL 14.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use helios_fhir::FhirVersion;
use helios_sof::arrow::array::Array;
use helios_sof::arrow::util::display::array_value_to_string;
use serde_json::{Value, json};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;

use crate::backends::postgres::{PostgresBackend, PostgresConfig};
use crate::core::ResourceStorage;
use crate::core::sof_runner::{
    NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder, SofRunner, ViewFilters,
    ViewSlice,
};
use crate::tenant::{TenantContext, TenantId, TenantPermissions};

use super::compiler::{
    SqlDialect, compile_view_definition_dialect, compile_view_definition_with_fusion,
};

fn cond(id: &str, code: Option<Value>) -> (String, Value) {
    let mut r = json!({"resourceType": "Condition", "id": id});
    if let Some(c) = code {
        r["code"] = c;
    }
    ("Condition".to_string(), r)
}

fn cond_subject(id: &str, subject: Value) -> (String, Value) {
    (
        "Condition".to_string(),
        json!({"resourceType": "Condition", "id": id, "subject": subject}),
    )
}

fn enc(id: &str, hosp: Option<Value>) -> (String, Value) {
    let mut r = json!({"resourceType": "Encounter", "id": id});
    if let Some(h) = hosp {
        r["hospitalization"] = h;
    }
    ("Encounter".to_string(), r)
}

fn res(v: Value) -> (String, Value) {
    (v["resourceType"].as_str().unwrap().to_string(), v)
}

fn probe_resources() -> Vec<(String, Value)> {
    vec![
        cond(
            "c01",
            Some(
                json!({"text":"T","coding":[{"system":"s1","code":"A","display":"dA"},{"system":"s2","code":"B"}]}),
            ),
        ),
        cond("c02", Some(json!({"text":"only"}))),
        cond("c03", Some(json!({"coding":[]}))),
        cond("c04", Some(json!({}))),
        cond("c05", None),
        cond(
            "c06",
            Some(
                json!([{"text":"F","coding":[{"code":"A1"},{"code":"A2"}]},{"text":"S","coding":[{"code":"B1"}]}]),
            ),
        ),
        cond("c07", Some(Value::Null)),
        cond("c08", Some(json!({"coding":null}))),
        cond(
            "c09",
            Some(
                json!([null,[{"coding":[{"code":"NESTED"}]}],{"coding":[{"code":"OK"}]},{"coding":[]}]),
            ),
        ),
        cond("c10", Some(json!("str"))),
        cond("c11", Some(json!(5))),
        cond("c12", Some(json!(true))),
        cond("c13", Some(json!([]))),
        cond("c14", Some(json!([[{"coding":[{"code":"N2"}]}]]))),
        cond("c15", Some(json!([[[{"coding":[{"code":"N3"}]}]]]))),
        // Keyless objects before and between keyed objects in array intermediates.
        cond(
            "c16",
            Some(json!([{"text":"nocoding"},{"coding":[{"code":"AFTER"}]}])),
        ),
        cond(
            "c17",
            Some(json!([{"coding":[{"code":"X"}]},{"text":"mid"},{"coding":[{"code":"Y"}]}])),
        ),
        cond("c18", Some(json!({"coding":{"code":"OBJ"}}))),
        cond("c19", Some(json!({"coding":"s"}))),
        cond("c20", Some(json!({"coding":7}))),
        cond("c21", Some(json!({"coding":false}))),
        cond("c22", Some(json!({"coding":[[{"code":"INNERARR"}]]}))),
        cond(
            "c23",
            Some(json!({"coding":[null,{"code":"M1"},"s",3,[],{},true]})),
        ),
        cond("c24", Some(json!([{"coding":{"code":"AOBJ"}}]))),
        cond("c25", Some(json!([{"coding":null}]))),
        cond("c26", Some(json!([{"coding":"s"}]))),
        cond("c27", Some(json!([{"coding":[[{"code":"deep"}]]}]))),
        cond("c28", Some(json!([{"coding":[]}]))),
        cond("c29", Some(json!([{}]))),
        cond("c30", Some(json!([null]))),
        cond("c31", Some(json!(["s", 1, true]))),
        cond(
            "c32",
            Some(
                json!({"coding":[{"code":1},{"code":{"x":1}},{"code":["a","b"]},{"code":null},{"code":true}]}),
            ),
        ),
        cond(
            "c33",
            Some(json!([{"coding":[]},{"coding":[{"code":"LATE"}]}])),
        ),
        cond(
            "c34",
            Some(
                json!([{"coding":[{"code":"E1","extension":[{"url":"u1"},{"url":"u2"}]}]},{"coding":[{"code":"E2","extension":[{"url":"u3"}]}]}]),
            ),
        ),
        cond(
            "c35",
            Some(json!({"coding":[{"code":"E0","extension":[{"url":"u0"}]},{"code":"E00"}]})),
        ),
        cond(
            "c36",
            Some(
                json!([{"coding":[{"code":"P"}]},[{"coding":[{"code":"Q"}]}],{"coding":{"code":"R"}},{"coding":null},{"coding":"zz"}]),
            ),
        ),
        cond(
            "c37",
            Some(json!({"text":["t1","t2"],"coding":[{"code":"TXT"}]})),
        ),
        cond(
            "c38",
            Some(json!([{"text":"ta"},{"text":["tb","tc"]},{"nope":1}])),
        ),
        cond("c39", Some(json!([[]]))),
        cond("c40", Some(json!([{},{"coding":[{"code":"Z"}]}]))),
        cond("c41", Some(json!({"text":null,"coding":[{"code":"TN"}]}))),
        cond_subject(
            "s01",
            json!({"identifier":{"type":{"text":"ty","coding":[{"code":"S1"},{"code":"S2"}]}}}),
        ),
        cond_subject(
            "s02",
            json!([{"identifier":{"type":{"coding":[{"code":"SA"}]}}},{"identifier":[{"type":{"coding":[{"code":"SB"}]}},{"type":[{"coding":[{"code":"SC"}]},{},{"coding":{"code":"SD"}}]}]}]),
        ),
        cond_subject("s03", json!({"identifier":{"type":"str"}})),
        cond_subject(
            "s04",
            json!({"identifier":[{},{"type":{"coding":[{"code":"SE"}]}}]}),
        ),
        cond_subject("s05", json!({"reference":"Patient/x"})),
        cond_subject(
            "s06",
            json!({"identifier":{"type":[{"text":"a"},{"text":"b"}]}}),
        ),
        enc(
            "e01",
            Some(
                json!({"dischargeDisposition":{"text":"dt","coding":[{"code":"home"},{"code":"snf"}]}}),
            ),
        ),
        enc(
            "e02",
            Some(
                json!([{"dischargeDisposition":{"coding":[{"code":"ha"}]}},{"dischargeDisposition":{"coding":[{"code":"hb"}]}}]),
            ),
        ),
        enc(
            "e03",
            Some(
                json!({"dischargeDisposition":[{"coding":[{"code":"da"}]},{"coding":[{"code":"db"}]}]}),
            ),
        ),
        enc("e04", None),
        enc(
            "e05",
            Some(
                json!([{"dischargeDisposition":[{"coding":[{"code":"aa"}]},{"coding":[{"code":"ab"}]}]},{"dischargeDisposition":[{"coding":[{"code":"ba"}]}]}]),
            ),
        ),
        enc("e06", Some(json!("str"))),
        enc("e07", Some(json!({"dischargeDisposition":5}))),
        enc("e08", Some(json!([]))),
        enc("e09", Some(json!({"dischargeDisposition":[]}))),
        enc("e10", Some(json!({"dischargeDisposition":{}}))),
        enc("e11", Some(json!({}))),
        enc(
            "e12",
            Some(json!({"dischargeDisposition":{"coding":{"code":"obj"}}})),
        ),
        enc("e13", Some(json!({"dischargeDisposition":{"coding":null}}))),
        enc(
            "e14",
            Some(json!([{},{"dischargeDisposition":{"coding":[{"code":"late"}]}}])),
        ),
        enc(
            "e15",
            Some(json!({"dischargeDisposition":[{},{"coding":[{"code":"late2"}]}]})),
        ),
        enc(
            "e16",
            Some(json!({"dischargeDisposition":[{"coding":[]},{"coding":[{"code":"late3"}]}]})),
        ),
        enc("e17", Some(Value::Null)),
        enc("e18", Some(json!({"dischargeDisposition":null}))),
        enc(
            "e19",
            Some(json!([[{"dischargeDisposition":{"coding":[{"code":"nest"}]}}]])),
        ),
        enc(
            "e20",
            Some(
                json!([{"dischargeDisposition":"s"},{"dischargeDisposition":[{"coding":"s"},{"coding":[{"code":"x"}]}]}]),
            ),
        ),
        enc(
            "e21",
            Some(json!({"dischargeDisposition":[[{"coding":[{"code":"nn"}]}]]})),
        ),
        enc(
            "e22",
            Some(
                json!([null,{"dischargeDisposition":null},{"dischargeDisposition":{"coding":[{"code":"zz"}]}}]),
            ),
        ),
        enc("e23", Some(json!({"dischargeDisposition":{"coding":[]}}))),
        res(
            json!({"resourceType":"Patient","id":"p01","contact":[{"name":{"family":"F1","given":["g1","g2"]}},{"relationship":[{"text":"x"}]},{"name":{"family":"F3","given":["g3"]}}]}),
        ),
        res(json!({"resourceType":"Patient","id":"p02"})),
        res(
            json!({"resourceType":"Patient","id":"p03","contact":[{"name":[{"family":"A1","given":["x"]},{"family":"A2"}]}]}),
        ),
        res(json!({"resourceType":"Patient","id":"p04","contact":{"name":{"given":"single"}}})),
        res(
            json!({"resourceType":"Patient","id":"p05","contact":[{"name":"str"},{"name":{"given":[["n"]]}},{"name":[{},{"given":["late"]}]}]}),
        ),
        res(
            json!({"resourceType":"Patient","id":"p06","maritalStatus":{"coding":[{"code":"M"}]},"managingOrganization":{"identifier":{"value":"org1"}}}),
        ),
        res(
            json!({"resourceType":"Patient","id":"p07","maritalStatus":[{"coding":[{"code":"M1"}]},{"coding":[{"code":"M2"}]}],"managingOrganization":[{"identifier":{"value":"o1"}},{"identifier":[{"value":"o2"},{"value":"o3"}]},{}]}),
        ),
        res(
            json!({"resourceType":"Patient","id":"p08","maritalStatus":null,"managingOrganization":{"identifier":null}}),
        ),
        res(
            json!({"resourceType":"Patient","id":"p09","managingOrganization":{"identifier":[{"value":"arr1"},{"value":"arr2"}]}}),
        ),
        res(
            json!({"resourceType":"Patient","id":"p10","managingOrganization":"str","maritalStatus":[{},{"coding":[{"code":"ML"}]}]}),
        ),
        res(
            json!({"resourceType":"Patient","id":"p11","contact":[{},{"name":{"given":["afterEmpty"]}}]}),
        ),
        res(
            json!({"resourceType":"Observation","id":"o01","status":"final","code":{"coding":[{"code":"C1"}]},"valueCodeableConcept":{"coding":[{"code":"V1"}]}}),
        ),
        res(
            json!({"resourceType":"Observation","id":"o02","status":"final","code":[{"coding":[{"code":"C2"}]},{"coding":[{"code":"C3"}]}],"valueCodeableConcept":[{"coding":[{"code":"V2"}]},{"coding":[{"code":"V3"}]}]}),
        ),
        res(
            json!({"resourceType":"Observation","id":"o03","status":"final","code":[{},{"coding":[{"code":"C4"}]}],"valueCodeableConcept":[{},{"coding":[{"code":"V4"}]}]}),
        ),
        res(json!({"resourceType":"Observation","id":"o04","status":"final"})),
        // ---- CE-4: cross-version focus ambiguity fixtures (Direction A & B) ----
        res(
            json!({"resourceType":"ServiceRequest","id":"x-sr1","code":{"extension":[{"url":"u1","valueCoding":[{"code":"ARR"}]},{"url":"u2","valueCoding":{"code":"OBJ"}},{"url":"u3","valueCodeableConcept":[{"coding":[{"code":"N1"}]},{"coding":[{"code":"N2"}]}]},{"url":"u4","valueCodeableConcept":{"coding":[{"code":"N3"}],"text":"t3"}}]}}),
        ),
        res(
            json!({"resourceType":"ServiceRequest","id":"x-sr2","code":[{"extension":[{"url":"u5","valueCoding":{"code":"IN-ARR"}}]},{"text":"none"},{"extension":[{"url":"u6","valueCoding":[{"code":"A0"},{"code":"A1"}]}]}]}),
        ),
        res(
            json!({"resourceType":"Immunization","id":"x-im1","manufacturer":{"extension":[{"url":"u1","valuePeriod":[{"start":"2020"}]},{"url":"u2","valuePeriod":{"start":"2021"}}]}}),
        ),
        res(
            json!({"resourceType":"Task","id":"x-t1","statusReason":{"extension":[{"url":"u","valueCodeableConcept":[{"text":"T"}]},{"url":"v","valueCodeableConcept":{"text":"V"}}]}}),
        ),
        res(
            json!({"resourceType":"Substance","id":"x-su1","code":{"extension":[{"url":"u","valueQuantity":[{"unit":"mg"}]}]}}),
        ),
        res(
            json!({"resourceType":"Device","id":"x-d1","definition":{"extension":[{"url":"u","valueReference":[{"reference":"X/1"}]},{"url":"v","valueReference":{"reference":"X/2"}}]}}),
        ),
        res(
            json!({"resourceType":"Observation","id":"x-ob1","status":"final","valueSampledData":{"period":{"extension":[{"url":"u","valueAddress":[{"city":"ARR"}]},{"url":"v","valueAddress":{"city":"OBJ"}}]}}}),
        ),
        res(
            json!({"resourceType":"Observation","id":"x-ob3","status":"final","valueSampledData":[{"period":{"extension":[{"url":"w","valueAddress":[{"city":"A2"},{"city":"A3"}]}]}}]}),
        ),
    ]
}

fn view_doc(resource: &str, select: Value) -> Value {
    json!({"resourceType":"ViewDefinition","resource":resource,"status":"active","select":select})
}

fn with_id(resource: &str, clause: Value) -> Value {
    view_doc(
        resource,
        json!([{"column":[{"name":"id","path":"id"}]}, clause]),
    )
}

fn fe_both(out: &mut Vec<(String, Value)>, name: &str, resource: &str, path: &str, columns: Value) {
    for kind in ["forEach", "forEachOrNull"] {
        out.push((
            format!("{name}.{kind}"),
            with_id(resource, json!({kind: path, "column": columns.clone()})),
        ));
    }
}

fn probe_views() -> Vec<(String, Value)> {
    let mut o: Vec<(String, Value)> = Vec::new();
    let code_cols = json!([{"name":"c","path":"code"},{"name":"d","path":"display"},{"name":"idx","path":"%rowIndex"}]);
    let code_cols_noidx = json!([{"name":"c","path":"code"},{"name":"d","path":"display"}]);
    let code_only = json!([{"name":"c","path":"code"}]);
    let this = json!([{"name":"v","path":"$this"},{"name":"idx","path":"%rowIndex"}]);
    let this_noidx = json!([{"name":"v","path":"$this"}]);

    // ---- Condition.code.coding ----
    fe_both(&mut o, "cc", "Condition", "code.coding", code_cols.clone());
    fe_both(
        &mut o,
        "cc.noidx",
        "Condition",
        "code.coding",
        code_cols_noidx.clone(),
    );
    o.push((
        "cc.root".into(),
        view_doc(
            "Condition",
            json!([
                {"column":[{"name":"id","path":"id"},{"name":"text","path":"code.text"}]},
                {"forEach":"code.coding","column":code_cols.clone()}
            ]),
        ),
    ));
    o.push((
        "cc.root.noidx".into(),
        view_doc(
            "Condition",
            json!([
                {"column":[{"name":"id","path":"id"},{"name":"text","path":"code.text"}]},
                {"forEach":"code.coding","column":code_cols_noidx.clone()}
            ]),
        ),
    ));
    o.push((
        "cc.noid".into(),
        view_doc(
            "Condition",
            json!([{"forEach":"code.coding","column":code_only.clone()}]),
        ),
    ));
    o.push((
        "cc.noid.ornull".into(),
        view_doc(
            "Condition",
            json!([{"forEachOrNull":"code.coding","column":code_only.clone()}]),
        ),
    ));
    fe_both(
        &mut o,
        "cc.where",
        "Condition",
        "code.coding.where(code = 'A1')",
        code_cols.clone(),
    );
    fe_both(
        &mut o,
        "cc.where.noidx",
        "Condition",
        "code.coding.where(code = 'A1')",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "cc.whereexists.noidx",
        "Condition",
        "code.coding.where(code.exists())",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "cc.first",
        "Condition",
        "code.coding.first()",
        code_only.clone(),
    );
    fe_both(
        &mut o,
        "cc.idx0",
        "Condition",
        "code.coding[0]",
        code_only.clone(),
    );
    fe_both(
        &mut o,
        "cc.idx1",
        "Condition",
        "code.coding[1]",
        code_only.clone(),
    );
    fe_both(
        &mut o,
        "cc.idx2",
        "Condition",
        "code.coding[2]",
        code_only.clone(),
    );
    fe_both(
        &mut o,
        "cc.where.first",
        "Condition",
        "code.coding.where(code.exists()).first()",
        code_only.clone(),
    );
    fe_both(
        &mut o,
        "cc.where.idx1",
        "Condition",
        "code.coding.where(code.exists())[1]",
        code_only.clone(),
    );
    for kind in ["forEach", "forEachOrNull"] {
        o.push((
            format!("cc.idx0.nested.{kind}"),
            with_id(
                "Condition",
                json!({kind:"code.coding[0]","select":[{"column":code_only.clone()}]}),
            ),
        ));
        o.push((
            format!("cc.idx1.nested.fe.{kind}"),
            with_id(
                "Condition",
                json!({kind:"code.coding[1]","select":[
                    {"column":code_only.clone()},
                    {"forEachOrNull":"extension","column":[{"name":"u","path":"url"}]}
                ]}),
            ),
        ));
        for inner in ["forEach", "forEachOrNull"] {
            o.push((
                format!("cc.{kind}.ext.{inner}"),
                with_id(
                    "Condition",
                    json!({kind:"code.coding","column":code_cols.clone(),
                        "select":[{inner:"extension","column":[{"name":"u","path":"url"},{"name":"eidx","path":"%rowIndex"}]}]}),
                ),
            ));
            // Outer does NOT read `%rowIndex` (fuses), inner DOES read `%rowIndex`.
            o.push((
                format!("cc.{kind}.noidx.ext.{inner}"),
                with_id(
                    "Condition",
                    json!({kind:"code.coding","column":code_cols_noidx.clone(),
                        "select":[{inner:"extension","column":[{"name":"u","path":"url"},{"name":"eidx","path":"%rowIndex"}]}]}),
                ),
            ));
            o.push((
                format!("code.{kind}.coding.{inner}"),
                with_id(
                    "Condition",
                    json!({kind:"code","column":[{"name":"t","path":"text"},{"name":"oidx","path":"%rowIndex"}],
                        "select":[{inner:"coding","column":code_cols.clone()}]}),
                ),
            ));
        }
        o.push((
            format!("cc.{kind}.repeat"),
            with_id(
                "Condition",
                json!({kind:"code.coding","column":code_only.clone(),
                    "select":[{"repeat":["extension"],"column":[{"name":"u","path":"url"}]}]}),
            ),
        ));
    }
    o.push((
        "cc.union".into(),
        view_doc(
            "Condition",
            json!([{"column":[{"name":"id","path":"id"}],"unionAll":[
                {"forEach":"code.coding","column":[{"name":"c","path":"code"}]},
                {"forEachOrNull":"code.coding","column":[{"name":"c","path":"display"}]}
            ]}]),
        ),
    ));
    o.push((
        "cc.union.mixed".into(),
        view_doc(
            "Condition",
            json!([{"column":[{"name":"id","path":"id"}],"unionAll":[
                {"forEach":"code.coding","column":[{"name":"c","path":"code"}]},
                {"forEach":"code","column":[{"name":"c","path":"text"}]},
                {"forEachOrNull":"subject.identifier.type.coding","column":[{"name":"c","path":"code"}]}
            ]}]),
        ),
    ));
    o.push((
        "cc.union.top".into(),
        view_doc(
            "Condition",
            json!([{"unionAll":[
                {"column":[{"name":"id","path":"id"}],"select":[{"forEach":"code.coding","column":[{"name":"c","path":"code"},{"name":"i","path":"%rowIndex"}]}]},
                {"column":[{"name":"id","path":"id"}],"select":[{"forEachOrNull":"code.coding","column":[{"name":"c","path":"code"},{"name":"i","path":"%rowIndex"}]}]}
            ]}]),
        ),
    ));
    let mut w1 = with_id(
        "Condition",
        json!({"forEach":"code.coding","column":code_cols_noidx.clone()}),
    );
    w1["where"] = json!([{"path":"code.coding.exists()"}]);
    o.push(("cc.viewwhere.exists".into(), w1));
    let mut w2 = with_id(
        "Condition",
        json!({"forEachOrNull":"code.coding","column":code_cols_noidx.clone()}),
    );
    w2["where"] = json!([{"path":"code.text = 'T' or code.text.empty()"}]);
    o.push(("cc.viewwhere.text".into(), w2));
    let mut w3 = with_id(
        "Condition",
        json!({"forEach":"code.coding.where(code = %want)","column":code_cols_noidx.clone()}),
    );
    w3["constant"] = json!([{"name":"want","valueString":"B1"}]);
    o.push(("cc.constant".into(), w3));
    fe_both(
        &mut o,
        "cc.leafscalar",
        "Condition",
        "code.coding.code",
        this.clone(),
    );
    fe_both(
        &mut o,
        "cc.leafscalar.noidx",
        "Condition",
        "code.coding.code",
        this_noidx.clone(),
    );
    fe_both(&mut o, "c.text", "Condition", "code.text", this.clone());
    fe_both(
        &mut o,
        "c.text.noidx",
        "Condition",
        "code.text",
        this_noidx.clone(),
    );
    fe_both(
        &mut o,
        "c.only",
        "Condition",
        "code",
        json!([{"name":"t","path":"text"},{"name":"idx","path":"%rowIndex"}]),
    );
    // ---- 4-step Condition.subject.identifier.type.coding ----
    fe_both(
        &mut o,
        "cc.4step",
        "Condition",
        "subject.identifier.type.coding",
        code_cols.clone(),
    );
    fe_both(
        &mut o,
        "cc.4step.noidx",
        "Condition",
        "subject.identifier.type.coding",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "cc.3scalar",
        "Condition",
        "subject.identifier.type",
        json!([{"name":"t","path":"text"},{"name":"idx","path":"%rowIndex"}]),
    );
    fe_both(
        &mut o,
        "cc.3scalar.noidx",
        "Condition",
        "subject.identifier.type",
        json!([{"name":"t","path":"text"}]),
    );
    fe_both(
        &mut o,
        "cc.2scalar",
        "Condition",
        "subject.identifier",
        json!([{"name":"val","path":"value"},{"name":"idx","path":"%rowIndex"}]),
    );
    fe_both(
        &mut o,
        "cc.2scalar.noidx",
        "Condition",
        "subject.identifier",
        json!([{"name":"val","path":"value"}]),
    );
    fe_both(
        &mut o,
        "cc.4step.idx0",
        "Condition",
        "subject.identifier.type.coding[0]",
        code_only.clone(),
    );
    o.push((
        "cc.sibling".into(),
        view_doc(
            "Condition",
            json!([
                {"column":[{"name":"id","path":"id"}]},
                {"forEach":"code.coding","column":[{"name":"c","path":"code"},{"name":"i1","path":"%rowIndex"}]},
                {"forEachOrNull":"subject.identifier.type.coding","column":[{"name":"s","path":"code"},{"name":"i2","path":"%rowIndex"}]}
            ]),
        ),
    ));
    o.push((
        "cc.sibling.noidx".into(),
        view_doc(
            "Condition",
            json!([
                {"column":[{"name":"id","path":"id"}]},
                {"forEach":"code.coding","column":[{"name":"c","path":"code"}]},
                {"forEachOrNull":"subject.identifier.type.coding","column":[{"name":"s","path":"code"}]}
            ]),
        ),
    ));
    fe_both(
        &mut o,
        "cc.collection",
        "Condition",
        "code.coding",
        json!([{"name":"c","path":"code"},{"name":"exts","path":"extension.url","collection":true}]),
    );
    fe_both(
        &mut o,
        "cc.typed",
        "Condition",
        "code.coding",
        json!([{"name":"c","path":"code","type":"code"},{"name":"d","path":"display","type":"string"},{"name":"has","path":"code.exists()"},{"name":"n","path":"%rowIndex","type":"integer"}]),
    );
    fe_both(
        &mut o,
        "cc.typed.noidx",
        "Condition",
        "code.coding",
        json!([{"name":"c","path":"code","type":"code"},{"name":"d","path":"display","type":"string"},{"name":"has","path":"code.exists()"}]),
    );
    fe_both(
        &mut o,
        "cc.unknown.leaf",
        "Condition",
        "code.bogus",
        this_noidx.clone(),
    );
    fe_both(
        &mut o,
        "cc.unknown.first",
        "Condition",
        "bogus.coding",
        code_only.clone(),
    );
    fe_both(
        &mut o,
        "cc.unknown.tail",
        "Condition",
        "code.coding.bogus",
        this_noidx.clone(),
    );
    fe_both(
        &mut o,
        "cc.key",
        "Condition",
        "code.coding",
        json!([{"name":"k","path":"%resource.id"},{"name":"c","path":"code"}]),
    );

    // ---- Encounter 3-step ----
    fe_both(
        &mut o,
        "e3",
        "Encounter",
        "hospitalization.dischargeDisposition.coding",
        code_cols.clone(),
    );
    fe_both(
        &mut o,
        "e3.noidx",
        "Encounter",
        "hospitalization.dischargeDisposition.coding",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "e2scalar",
        "Encounter",
        "hospitalization.dischargeDisposition",
        json!([{"name":"t","path":"text"},{"name":"idx","path":"%rowIndex"}]),
    );
    fe_both(
        &mut o,
        "e2scalar.noidx",
        "Encounter",
        "hospitalization.dischargeDisposition",
        json!([{"name":"t","path":"text"}]),
    );
    fe_both(
        &mut o,
        "e3.first",
        "Encounter",
        "hospitalization.dischargeDisposition.coding.first()",
        code_only.clone(),
    );
    fe_both(
        &mut o,
        "e3.idx1",
        "Encounter",
        "hospitalization.dischargeDisposition.coding[1]",
        code_only.clone(),
    );
    fe_both(
        &mut o,
        "e3.where",
        "Encounter",
        "hospitalization.dischargeDisposition.coding.where(code != 'ha')",
        code_cols.clone(),
    );
    fe_both(
        &mut o,
        "e3.where.noidx",
        "Encounter",
        "hospitalization.dischargeDisposition.coding.where(code != 'ha')",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "e3.leaf.noidx",
        "Encounter",
        "hospitalization.dischargeDisposition.coding.code",
        this_noidx.clone(),
    );
    for outer in ["forEach", "forEachOrNull"] {
        for inner in ["forEach", "forEachOrNull"] {
            o.push((
                format!("e.hosp.{outer}.ddcoding.{inner}"),
                with_id(
                    "Encounter",
                    json!({outer:"hospitalization","column":[{"name":"oidx","path":"%rowIndex"}],
                        "select":[{inner:"dischargeDisposition.coding","column":code_cols.clone()}]}),
                ),
            ));
            o.push((
                format!("e.hosp.{outer}.ddcoding.{inner}.noidx"),
                with_id(
                    "Encounter",
                    json!({outer:"hospitalization","column":[{"name":"oidx","path":"%rowIndex"}],
                        "select":[{inner:"dischargeDisposition.coding","column":code_cols_noidx.clone()}]}),
                ),
            ));
        }
    }

    // ---- Patient ----
    fe_both(
        &mut o,
        "p.contact.name",
        "Patient",
        "contact.name",
        json!([{"name":"f","path":"family"},{"name":"idx","path":"%rowIndex"}]),
    );
    fe_both(
        &mut o,
        "p.contact.name.given",
        "Patient",
        "contact.name.given",
        this.clone(),
    );
    fe_both(
        &mut o,
        "p.contact.name.given.noidx",
        "Patient",
        "contact.name.given",
        this_noidx.clone(),
    );
    fe_both(
        &mut o,
        "p.marital",
        "Patient",
        "maritalStatus.coding",
        code_cols.clone(),
    );
    fe_both(
        &mut o,
        "p.marital.noidx",
        "Patient",
        "maritalStatus.coding",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "p.org.identifier.noidx",
        "Patient",
        "managingOrganization.identifier",
        json!([{"name":"val","path":"value"}]),
    );
    fe_both(
        &mut o,
        "p.org.identifier.value.noidx",
        "Patient",
        "managingOrganization.identifier.value",
        this_noidx.clone(),
    );
    for outer in ["forEach", "forEachOrNull"] {
        for inner in ["forEach", "forEachOrNull"] {
            o.push((
                format!("p.contact.{outer}.namegiven.{inner}"),
                with_id(
                    "Patient",
                    json!({outer:"contact","column":[{"name":"oidx","path":"%rowIndex"}],
                        "select":[{inner:"name.given","column":this.clone()}]}),
                ),
            ));
            o.push((
                format!("p.contact.{outer}.namegiven.{inner}.noidx"),
                with_id(
                    "Patient",
                    json!({outer:"contact","column":[{"name":"oidx","path":"%rowIndex"}],
                        "select":[{inner:"name.given","column":this_noidx.clone()}]}),
                ),
            ));
        }
    }

    // ---- Observation (including `ofType(CodeableConcept).coding`) ----
    fe_both(
        &mut o,
        "o.code.coding",
        "Observation",
        "code.coding",
        code_cols.clone(),
    );
    fe_both(
        &mut o,
        "o.code.coding.noidx",
        "Observation",
        "code.coding",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "o.value.oftype",
        "Observation",
        "value.ofType(CodeableConcept).coding",
        code_cols.clone(),
    );
    fe_both(
        &mut o,
        "o.value.oftype.noidx",
        "Observation",
        "value.ofType(CodeableConcept).coding",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "o.valuecc",
        "Observation",
        "valueCodeableConcept.coding",
        code_cols.clone(),
    );
    fe_both(
        &mut o,
        "o.valuecc.noidx",
        "Observation",
        "valueCodeableConcept.coding",
        code_cols_noidx.clone(),
    );
    fe_both(
        &mut o,
        "o.ext",
        "Observation",
        "extension('http://x').value.ofType(CodeableConcept).coding",
        code_only.clone(),
    );

    // ---- CE-3: nested select with present-but-unusable iteration keys reading %rowIndex ----
    // The compiler ignores non-string `forEach`/`forEachOrNull` and non-array `repeat`,
    // so columns inside such a nested select read the enclosing iteration's `%rowIndex`.
    let ce3_nested_variants: [(&str, Value); 8] = [
        (
            "null.fe",
            json!({"forEach": null, "column": [{"name": "i", "path": "%rowIndex"}]}),
        ),
        (
            "null.feon",
            json!({"forEachOrNull": null, "column": [{"name": "i", "path": "%rowIndex"}]}),
        ),
        (
            "null.repeat",
            json!({"repeat": null, "column": [{"name": "i", "path": "%rowIndex"}]}),
        ),
        (
            "num.fe",
            json!({"forEach": 123, "column": [{"name": "i", "path": "%rowIndex"}]}),
        ),
        (
            "num.feon",
            json!({"forEachOrNull": 123, "column": [{"name": "i", "path": "%rowIndex"}]}),
        ),
        (
            "num.repeat",
            json!({"repeat": 123, "column": [{"name": "i", "path": "%rowIndex"}]}),
        ),
        (
            "str.repeat",
            json!({"repeat": "code.coding", "column": [{"name": "i", "path": "%rowIndex"}]}),
        ),
        (
            "null.both",
            json!({"forEach": null, "forEachOrNull": null, "column": [{"name": "i", "path": "%rowIndex"}]}),
        ),
    ];
    for (prefix, rt, path) in [
        ("ce3.cc", "Condition", "code.coding"),
        (
            "ce3.e3",
            "Encounter",
            "hospitalization.dischargeDisposition.coding",
        ),
    ] {
        for outer in ["forEach", "forEachOrNull"] {
            for (tag, nested_clause) in &ce3_nested_variants {
                o.push((
                    format!("{prefix}.{outer}.{tag}"),
                    with_id(
                        rt,
                        json!({
                            outer: path,
                            "column": [{"name": "c", "path": "code"}],
                            "select": [nested_clause.clone()]
                        }),
                    ),
                ));
            }
        }
    }
    // ---- CE-4: cross-version focus ambiguity (Direction A & Direction B) ----
    fe_both(
        &mut o,
        "ce4.amb.sr",
        "ServiceRequest",
        "code.extension",
        json!([
            {"name":"u","path":"url"},
            {"name":"c","path":"valueCoding.code"},
            {"name":"o","path":"value.ofType(Coding).code"},
            {"name":"t","path":"valueCodeableConcept.text"},
            {"name":"cc","path":"valueCodeableConcept.coding.code"}
        ]),
    );
    fe_both(
        &mut o,
        "ce4.amb.im",
        "Immunization",
        "manufacturer.extension",
        json!([
            {"name":"u","path":"url"},
            {"name":"s","path":"valuePeriod.start"},
            {"name":"o","path":"value.ofType(Period).start"}
        ]),
    );
    fe_both(
        &mut o,
        "ce4.amb.task",
        "Task",
        "statusReason.extension",
        json!([
            {"name":"u","path":"url"},
            {"name":"t","path":"valueCodeableConcept.text"}
        ]),
    );
    fe_both(
        &mut o,
        "ce4.amb.su",
        "Substance",
        "code.extension",
        json!([
            {"name":"u","path":"url"},
            {"name":"q","path":"valueQuantity.unit"}
        ]),
    );
    fe_both(
        &mut o,
        "ce4.amb.dev",
        "Device",
        "definition.extension",
        json!([
            {"name":"u","path":"url"},
            {"name":"r","path":"valueReference.reference"}
        ]),
    );
    fe_both(
        &mut o,
        "ce4.amb.rev",
        "Observation",
        "valueSampledData.period.extension",
        json!([
            {"name":"u","path":"url"},
            {"name":"c","path":"valueAddress.city"}
        ]),
    );
    // ---- CE-5: nested zero-step `$this` forEach/forEachOrNull reading %rowIndex ----
    let ce5_cols = json!([
        {"name":"i","path":"%rowIndex"},
        {"name":"c","path":"code"}
    ]);
    o.push((
        "ce5.this.forEach".into(),
        with_id(
            "Condition",
            json!({
                "forEach": "code.coding",
                "select": [{"forEach": "$this", "column": ce5_cols}]
            }),
        ),
    ));
    o.push((
        "ce5.this.forEachOrNull".into(),
        with_id(
            "Condition",
            json!({
                "forEach": "code.coding",
                "select": [{"forEachOrNull": "$this", "column": ce5_cols}]
            }),
        ),
    ));
    o.push((
        "ce5.paren".into(),
        with_id(
            "Condition",
            json!({
                "forEach": "code.coding",
                "select": [{"forEach": "($this)", "column": ce5_cols}]
            }),
        ),
    ));
    o.push((
        "ce5.this_where".into(),
        with_id(
            "Condition",
            json!({
                "forEach": "code.coding",
                "select": [{"forEach": "$this.where(true)", "column": ce5_cols}]
            }),
        ),
    ));
    o.push((
        "ce5.this_where_first".into(),
        with_id(
            "Condition",
            json!({
                "forEach": "code.coding",
                "select": [{"forEachOrNull": "$this.where(true).first()", "column": ce5_cols}]
            }),
        ),
    ));
    o.push((
        "ce5.union".into(),
        with_id(
            "Condition",
            json!({
                "forEach": "code.coding",
                "unionAll": [
                    {"forEach": "$this", "column": ce5_cols},
                    {"forEachOrNull": "$this", "column": ce5_cols}
                ]
            }),
        ),
    ));
    o.push((
        "ce5.this2".into(),
        with_id(
            "Condition",
            json!({
                "forEach": "code.coding",
                "select": [{
                    "forEach": "$this",
                    "select": [{"forEach": "$this", "column": ce5_cols}]
                }]
            }),
        ),
    ));
    o.push((
        "ce5.sel_plain".into(),
        with_id(
            "Condition",
            json!({
                "forEach": "code.coding",
                "select": [{
                    "forEach": "$this",
                    "column": [{"name":"c","path":"code"}],
                    "select": [{"column": [{"name":"i","path":"%rowIndex"}]}]
                }]
            }),
        ),
    ));
    o.push((
        "ce5.outer_orNull".into(),
        with_id(
            "Condition",
            json!({
                "forEachOrNull": "code.coding",
                "select": [{"forEach": "$this", "column": ce5_cols}]
            }),
        ),
    ));
    o.push((
        "ce5.enc3".into(),
        with_id(
            "Encounter",
            json!({
                "forEach": "hospitalization.dischargeDisposition.coding",
                "select": [{"forEach": "$this", "column": ce5_cols}]
            }),
        ),
    ));
    o.push((
        "ce5.pat".into(),
        with_id(
            "Patient",
            json!({
                "forEach": "maritalStatus.coding",
                "select": [{"forEach": "$this", "column": ce5_cols}]
            }),
        ),
    ));
    o
}

async fn run_rows(
    runner: &dyn SofRunner,
    tenant: &TenantContext,
    view: &Value,
    filters: ViewFilters,
) -> Value {
    match runner.run_view(tenant, view.clone(), filters).await {
        Err(e) => json!({"err": e.to_string()}),
        Ok(mut stream) => {
            let mut out = Vec::new();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(row) => out.push(Value::String(serde_json::to_string(&row).unwrap())),
                    Err(e) => {
                        out.push(json!({"rowerr": e.to_string()}));
                        break;
                    }
                }
            }
            json!({"ok": out})
        }
    }
}

async fn run_columnar(runner: &dyn SofRunner, tenant: &TenantContext, view: &Value) -> Value {
    match runner
        .run_view_columnar(tenant, view.clone(), ViewFilters::default())
        .await
    {
        Err(e) => json!({"err": e.to_string()}),
        Ok(None) => json!({"none": true}),
        Ok(Some(mut stream)) => {
            let mut schema = Value::Null;
            let mut out = Vec::new();
            while let Some(batch) = stream.next().await {
                match batch {
                    Err(e) => {
                        out.push(json!({"rowerr": e.to_string()}));
                        break;
                    }
                    Ok(batch) => {
                        let fields: Vec<String> = batch
                            .schema()
                            .fields()
                            .iter()
                            .map(|f| {
                                format!("{}:{:?}:{}", f.name(), f.data_type(), f.is_nullable())
                            })
                            .collect();
                        schema = json!(fields);
                        for i in 0..batch.num_rows() {
                            let cells: Vec<Value> = batch
                                .columns()
                                .iter()
                                .map(|a| {
                                    if a.is_null(i) {
                                        Value::Null
                                    } else {
                                        Value::String(array_value_to_string(a, i).unwrap())
                                    }
                                })
                                .collect();
                            out.push(Value::Array(cells));
                        }
                    }
                }
            }
            json!({"schema": schema, "ok": out})
        }
    }
}

async fn run_native(
    runner: &dyn SofRunner,
    tenant: &TenantContext,
    view: &Value,
    peek: bool,
    export: bool,
    sql: &str,
) -> Value {
    let q = NativeSqlQuery {
        relations: vec![NativeRelation {
            name: "__sof_node_0".to_string(),
            display: "v".to_string(),
            labels: vec!["v".to_string()],
            source: NativeRelationSource::View(view.clone()),
            slice: None,
        }],
        sql: sql.to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 100_000,
        timeout: Duration::from_secs(60),
        peek,
        peek_order: PeekOrder::Preserve,
        export,
    };
    match runner.run_sql_query(tenant, q).await {
        Err(e) => json!({"err": format!("{e:?}")}),
        Ok(r) => {
            let mut out: Vec<String> = r
                .rows
                .iter()
                .map(|row| serde_json::to_string(row).unwrap())
                .collect();
            // A CTE read has no outer ORDER BY: compare as a multiset.
            out.sort();
            json!({
                "columns": r.columns,
                "types": format!("{:?}", r.column_types),
                "ok_sorted": out
            })
        }
    }
}

async fn run_all_modes(
    runner: &dyn SofRunner,
    export: &dyn SofRunner,
    tenant: &TenantContext,
    view: &Value,
    ids: &Arc<[String]>,
) -> Vec<(&'static str, Value)> {
    vec![
        (
            "plain",
            run_rows(runner, tenant, view, ViewFilters::default()).await,
        ),
        (
            "pinned",
            run_rows(
                runner,
                tenant,
                view,
                ViewFilters {
                    fhir_version: Some(FhirVersion::R4),
                    ..Default::default()
                },
            )
            .await,
        ),
        (
            "limit3",
            run_rows(
                runner,
                tenant,
                view,
                ViewFilters {
                    limit: Some(3),
                    ..Default::default()
                },
            )
            .await,
        ),
        (
            "limit7",
            run_rows(
                runner,
                tenant,
                view,
                ViewFilters {
                    limit: Some(7),
                    ..Default::default()
                },
            )
            .await,
        ),
        (
            "slice.all",
            run_rows(
                runner,
                tenant,
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Range {
                        after: String::new(),
                        through: "zzzz".into(),
                    }),
                    ..Default::default()
                },
            )
            .await,
        ),
        (
            "slice.part",
            run_rows(
                runner,
                tenant,
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Range {
                        after: "c05".into(),
                        through: "p05".into(),
                    }),
                    ..Default::default()
                },
            )
            .await,
        ),
        (
            "slice.part.pinned.limit5",
            run_rows(
                runner,
                tenant,
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Range {
                        after: "c05".into(),
                        through: "p05".into(),
                    }),
                    fhir_version: Some(FhirVersion::R4),
                    limit: Some(5),
                    ..Default::default()
                },
            )
            .await,
        ),
        (
            "slice.ids",
            run_rows(
                runner,
                tenant,
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Ids(ids.clone())),
                    ..Default::default()
                },
            )
            .await,
        ),
        (
            "export",
            run_rows(export, tenant, view, ViewFilters::default()).await,
        ),
        (
            "export.pinned",
            run_rows(
                export,
                tenant,
                view,
                ViewFilters {
                    fhir_version: Some(FhirVersion::R4),
                    ..Default::default()
                },
            )
            .await,
        ),
        ("columnar", run_columnar(runner, tenant, view).await),
        (
            "native",
            run_native(runner, tenant, view, false, false, "SELECT * FROM v").await,
        ),
        (
            "native.peek",
            run_native(runner, tenant, view, true, false, "SELECT * FROM v").await,
        ),
        (
            "native.export",
            run_native(runner, tenant, view, false, true, "SELECT * FROM v").await,
        ),
        (
            "native.count",
            run_native(
                runner,
                tenant,
                view,
                false,
                false,
                "SELECT count(*) AS n FROM v",
            )
            .await,
        ),
    ]
}

fn probe_view<'a>(views: &'a [(String, Value)], name: &str) -> &'a Value {
    views
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, view)| view)
        .unwrap_or_else(|| panic!("missing probe view {name}"))
}

fn compile_pg_sql(view: &Value, fusion: bool, what: &str) -> String {
    compile_view_definition_with_fusion(view, SqlDialect::Postgres, FhirVersion::R4, false, fusion)
        .expect(what)
        .sql
}

/// PostgreSQL SQL for `view` with scalar-prefix fusion enabled and disabled:
/// `(fused, unfused)`.
fn fused_and_unfused_sql(view: &Value) -> (String, String) {
    let fused_sql = compile_pg_sql(view, true, "fused compile");
    let unfused_sql = compile_pg_sql(view, false, "unfused compile");
    let default_sql = compile_view_definition_dialect(view, SqlDialect::Postgres, FhirVersion::R4)
        .expect("default compile")
        .sql;
    assert_eq!(
        default_sql, unfused_sql,
        "default compile_view_definition_dialect must match unfused SQL byte for byte"
    );
    (fused_sql, unfused_sql)
}

fn assert_fusion_fires_on_expected_views(views: &[(String, Value)]) {
    let mut must_fuse = vec![
        "cc.noidx.forEach",
        "cc.noidx.forEachOrNull",
        "cc.4step.noidx.forEach",
        "p.contact.name.given.noidx.forEach",
        "o.value.oftype.noidx.forEach",
    ];
    let mut must_not_fuse = vec![
        "cc.forEach",
        "e3.forEach",
        "cc.4step.forEach",
        "p.contact.name.given.forEach",
        "o.value.oftype.forEach",
        "cc.union.top",
        "ce3.cc.forEach.null.fe",
        "ce3.cc.forEach.null.feon",
        "ce3.cc.forEach.null.repeat",
        "ce3.cc.forEach.num.fe",
        "ce3.cc.forEach.num.feon",
        "ce3.cc.forEach.num.repeat",
        "ce3.cc.forEach.str.repeat",
        "ce3.cc.forEach.null.both",
        "ce3.cc.forEachOrNull.null.fe",
        "ce3.cc.forEachOrNull.str.repeat",
        "ce3.e3.forEach.null.fe",
        "ce3.e3.forEach.str.repeat",
        "ce3.e3.forEachOrNull.num.fe",
        "ce5.this.forEach",
        "ce5.this.forEachOrNull",
        "ce5.paren",
        "ce5.this_where",
        "ce5.this_where_first",
        "ce5.union",
        "ce5.this2",
        "ce5.sel_plain",
        "ce5.outer_orNull",
        "ce5.enc3",
        "ce5.pat",
    ];
    let all_versions_have_hosp = super::enabled_fhir_versions()
        .iter()
        .all(|&v| super::lookup_field_type(v, "Encounter", "hospitalization").is_some());
    if all_versions_have_hosp {
        must_fuse.push("e3.noidx.forEach");
    } else {
        must_not_fuse.push("e3.noidx.forEach");
    }
    // Under multi-version builds that include R5 (or R6), every CE-4 path
    // disagrees in type or presence across compiled versions and must stay
    // unfused on an unpinned scan.
    let has_r5_or_r6 = super::enabled_fhir_versions().iter().any(|&v| {
        v != FhirVersion::R4
            && super::lookup_field_type(v, "ServiceRequest", "code").map(|(t, _)| t)
                != Some("CodeableConcept")
    });
    if has_r5_or_r6 {
        must_not_fuse.extend([
            "ce4.amb.sr.forEach",
            "ce4.amb.sr.forEachOrNull",
            "ce4.amb.im.forEach",
            "ce4.amb.im.forEachOrNull",
            "ce4.amb.task.forEach",
            "ce4.amb.task.forEachOrNull",
            "ce4.amb.su.forEach",
            "ce4.amb.su.forEachOrNull",
            "ce4.amb.dev.forEach",
            "ce4.amb.dev.forEachOrNull",
            "ce4.amb.rev.forEach",
            "ce4.amb.rev.forEachOrNull",
        ]);
    }
    for expected in must_fuse {
        let (fused_sql, unfused_sql) = fused_and_unfused_sql(probe_view(views, expected));
        assert_ne!(
            fused_sql, unfused_sql,
            "expected scalar fusion to change SQL for {expected}"
        );
        assert!(
            fused_sql.matches("jsonb_array_elements(").count()
                < unfused_sql.matches("jsonb_array_elements(").count(),
            "expected fewer jsonb_array_elements unnests for {expected}:\nfused:\n{fused_sql}\nunfused:\n{unfused_sql}"
        );
    }
    for skipped in must_not_fuse {
        let (fused_sql, unfused_sql) = fused_and_unfused_sql(probe_view(views, skipped));
        assert_eq!(
            fused_sql, unfused_sql,
            "expected view {skipped} to match unfused SQL exactly"
        );
    }
}

/// Returns true when compiled PostgreSQL ViewDefinition SQL carries a
/// top-level `\nORDER BY ` clause at parenthesis depth 0 (outside CTEs,
/// subqueries, and window functions).
///
/// `emit_select` always appends a total `\nORDER BY …` at depth 0, whereas
/// `UNION ALL` (`emit_union`) and `WITH RECURSIVE` (`emit_recurse_*`) omit a
/// top-level `ORDER BY` so their full result order is undefined.
fn has_top_level_order_by(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else if in_double {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 1;
                } else {
                    in_double = false;
                }
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b'\n' if depth == 0 => {
                    const NEEDLE: &str = "\nORDER BY ";
                    if sql[i..].len() >= NEEDLE.len()
                        && sql[i..i + NEEDLE.len()].eq_ignore_ascii_case(NEEDLE)
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    false
}

/// Canonicalizes an unordered `run_rows` / `run_columnar` result by sorting
/// its `"ok"` row array while leaving `"schema"`, `"err"`, `"rowerr"`, and
/// `"none"` untouched.
fn canonicalize_multiset(val: &Value) -> Value {
    let mut out = val.clone();
    if let Some(arr) = out.get_mut("ok").and_then(Value::as_array_mut) {
        arr.sort_by_cached_key(|v| serde_json::to_string(v).unwrap());
    }
    out
}

/// For client-limited modes (`limit3`, `limit7`) on views whose SQL has no
/// outer `ORDER BY`, two equivalent unordered streams may emit different
/// prefixes of the same multiset. Verify matching ok/err shape, identical row
/// count, and that every returned row appears in `full_unfused` within its
/// multiset multiplicity.
fn unordered_limit_matches(fused_val: &Value, unfused_val: &Value, full_unfused: &Value) -> bool {
    let (Some(f_rows), Some(u_rows), Some(full_rows)) = (
        fused_val.get("ok").and_then(Value::as_array),
        unfused_val.get("ok").and_then(Value::as_array),
        full_unfused.get("ok").and_then(Value::as_array),
    ) else {
        return fused_val == unfused_val;
    };
    if f_rows.len() != u_rows.len() {
        return false;
    }
    let mut budget: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in full_rows {
        *budget
            .entry(serde_json::to_string(row).unwrap())
            .or_insert(0) += 1;
    }
    for row in f_rows {
        let key = serde_json::to_string(row).unwrap();
        match budget.get_mut(&key) {
            Some(rem) if *rem > 0 => *rem -= 1,
            _ => return false,
        }
    }
    true
}

async fn run_differential_parity_on_pg_tag(tag: &str) {
    let views = probe_views();
    assert_fusion_fires_on_expected_views(&views);

    let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
    let container = crate::container_cleanup::with_cleanup_label(
        Postgres::default()
            .with_tag(tag)
            .with_label("github.run_id", &run_id),
    )
    .start()
    .await
    .unwrap_or_else(|e| panic!("start PostgreSQL {tag}: {e}"));
    let port = container.get_host_port_ipv4(5432).await.expect("port");
    let host = container.get_host().await.expect("host").to_string();
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .expect("workspace data dir");
    let default_config = PostgresConfig {
        host,
        port,
        dbname: "postgres".to_string(),
        user: "postgres".to_string(),
        password: Some("postgres".to_string()),
        max_connections: 5,
        data_dir: Some(data_dir),
        ..Default::default()
    };
    assert!(
        !default_config.sof_scalar_foreach_fusion,
        "scalar forEach fusion must default to false"
    );
    let fused_config = PostgresConfig {
        sof_scalar_foreach_fusion: true,
        ..default_config.clone()
    };
    let unfused_backend = Arc::new(
        PostgresBackend::new(default_config)
            .await
            .expect("unfused backend"),
    );
    unfused_backend.init_schema().await.expect("schema");
    let fused_backend = Arc::new(
        PostgresBackend::new(fused_config)
            .await
            .expect("fused backend"),
    );
    let tenant = TenantContext::new(
        TenantId::new(format!("scalar-foreach-parity-{tag}")),
        TenantPermissions::full_access(),
    );
    for (rt, r) in probe_resources() {
        unfused_backend
            .create(&tenant, &rt, r, FhirVersion::R4)
            .await
            .expect("seed resource");
        // Distinct `last_updated` per resource stabilizes default row order.
        tokio::time::sleep(Duration::from_millis(3)).await;
    }

    let unfused_runner = unfused_backend.sof_runner().expect("unfused sof runner");
    let unfused_export = unfused_runner
        .for_export_job()
        .expect("unfused export runner");
    let fused_runner = fused_backend.sof_runner().expect("fused sof runner");
    let fused_export = fused_runner.for_export_job().expect("fused export runner");
    let ids: Arc<[String]> = [
        "c06", "c09", "c16", "c17", "c36", "c01", "c05", "e05", "e14", "e01", "e04", "p05", "p07",
        "p01", "p02", "o03", "s02", "s01", "x-sr1", "x-sr2", "x-im1", "x-t1", "x-su1", "x-d1",
        "x-ob1", "x-ob3",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();

    let mut mismatches = Vec::new();
    for (name, view) in &views {
        // Views whose compiled SQL carries a top-level `ORDER BY` (all non-union,
        // non-repeat views) have a total deterministic row order and are compared
        // in exact order. Bare `UNION ALL` and `repeat` views have no outer
        // `ORDER BY` (except on `slice.*`, where `runtime.rs` adds `ORDER BY 1..N`)
        // and are compared as multisets so PG plan scan order cannot cause flakes.
        let view_has_total_order = match compile_view_definition_with_fusion(
            view,
            SqlDialect::Postgres,
            FhirVersion::R4,
            false,
            true,
        ) {
            Ok(compiled) => has_top_level_order_by(&compiled.sql),
            Err(_) => true,
        };
        let fused = run_all_modes(
            fused_runner.as_ref(),
            fused_export.as_ref(),
            &tenant,
            view,
            &ids,
        )
        .await;
        let unfused = run_all_modes(
            unfused_runner.as_ref(),
            unfused_export.as_ref(),
            &tenant,
            view,
            &ids,
        )
        .await;
        let full_unfused_plain = unfused
            .iter()
            .find(|(m, _)| *m == "plain")
            .map(|(_, v)| v.clone())
            .unwrap_or(Value::Null);
        for ((mode, fused_val), (_, unfused_val)) in fused.into_iter().zip(unfused) {
            let mode_has_defined_order =
                view_has_total_order || mode.starts_with("slice.") || mode.starts_with("native");
            let equal = if mode_has_defined_order {
                fused_val == unfused_val
            } else if mode == "limit3" || mode == "limit7" {
                unordered_limit_matches(&fused_val, &unfused_val, &full_unfused_plain)
            } else {
                canonicalize_multiset(&fused_val) == canonicalize_multiset(&unfused_val)
            };
            if !equal {
                mismatches.push(format!(
                    "[{tag}] view={name} mode={mode} ordered={mode_has_defined_order}\n  fused:   {fused_val}\n  unfused: {unfused_val}"
                ));
            }
        }
    }
    drop(container);
    assert!(
        mismatches.is_empty(),
        "scalar-foreach fusion differed from unfused reference on PostgreSQL {tag} ({} mismatches):\n{}",
        mismatches.len(),
        mismatches
            .into_iter()
            .take(10)
            .collect::<Vec<_>>()
            .join("\n\n")
    );
}

#[test]
fn scalar_foreach_fusion_compile_and_order_guards() {
    let views = probe_views();
    assert_fusion_fires_on_expected_views(&views);

    // Non-union views emit a top-level ORDER BY; unionAll views do not.
    let ordered_sql = compile_pg_sql(probe_view(&views, "cc.noidx.forEach"), true, "ordered");
    assert!(
        has_top_level_order_by(&ordered_sql),
        "expected top-level ORDER BY in:\n{ordered_sql}"
    );
    let union_sql = compile_pg_sql(probe_view(&views, "cc.union.mixed"), true, "union");
    assert!(
        !has_top_level_order_by(&union_sql),
        "expected no top-level ORDER BY in unionAll:\n{union_sql}"
    );
}

/// With `HFS_SOF_PG_SCALAR_FOREACH_FUSION` unset (`false`), every default
/// compilation entry point (`compile_view_definition_dialect`,
/// `SqlRunPlan::compile`, `SqlRunPlan::compile_with_version_pin`,
/// `PostgresConfig::default()`) emits the exact unfused base SQL byte for byte
/// with zero `jsonb_path_query_array(` fusion wrappers across the entire
/// probe corpus.
#[test]
fn scalar_foreach_default_off_matches_unfused_sql_byte_for_byte() {
    const { assert!(!super::DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION) };
    assert!(!PostgresConfig::default().sof_scalar_foreach_fusion);

    let views = probe_views();
    let mut compiled_ok = 0usize;
    for (name, view) in &views {
        for pinned in [false, true] {
            let explicit_off = compile_view_definition_with_fusion(
                view,
                SqlDialect::Postgres,
                FhirVersion::R4,
                pinned,
                false,
            );
            if !pinned {
                let default_dialect =
                    compile_view_definition_dialect(view, SqlDialect::Postgres, FhirVersion::R4);
                assert_eq!(
                    default_dialect
                        .as_ref()
                        .map(|q| &q.sql)
                        .map_err(ToString::to_string),
                    explicit_off
                        .as_ref()
                        .map(|q| &q.sql)
                        .map_err(ToString::to_string),
                    "compile_view_definition_dialect diverged from unfused on {name}"
                );
            }
            let runtime_default = super::runtime::SqlRunPlan::compile_with_version_pin(
                view,
                SqlDialect::Postgres,
                FhirVersion::R4,
                pinned,
            )
            .and_then(|p| p.finish("t1", &ViewFilters::default()));
            let runtime_off = super::runtime::SqlRunPlan::compile_with_options(
                view,
                SqlDialect::Postgres,
                FhirVersion::R4,
                super::compile_view::PlanOptions {
                    version_pinned: pinned,
                    scalar_foreach_fusion: false,
                },
            )
            .and_then(|p| p.finish("t1", &ViewFilters::default()));
            assert_eq!(
                runtime_default
                    .as_ref()
                    .map(|p| &p.query.sql)
                    .map_err(ToString::to_string),
                runtime_off
                    .as_ref()
                    .map(|p| &p.query.sql)
                    .map_err(ToString::to_string),
                "SqlRunPlan default diverged from explicit-off on {name} (pinned={pinned})"
            );
            if let Ok(q) = explicit_off {
                compiled_ok += 1;
                assert!(
                    !q.sql.contains("jsonb_path_query_array("),
                    "unfused SQL for {name} (pinned={pinned}) must not contain fused fallback:\n{}",
                    q.sql
                );
            }
            if let Ok(p) = runtime_default {
                assert!(
                    !p.query.sql.contains("jsonb_path_query_array("),
                    "SqlRunPlan default must not fuse {name} (pinned={pinned}):\n{}",
                    p.query.sql
                );
            }
        }
    }
    assert!(
        compiled_ok >= 100,
        "expected >= 100 compiled probe views, got {compiled_ok}"
    );
}

/// Normalizes the final unnest alias (`fe.value`, `fe2.value`, `fe3.value`, …)
/// in the `SELECT ... \nFROM` header so column projections can be compared
/// directly between fused and unfused SQL.
fn normalized_select_header(sql: &str) -> String {
    let header = sql.split_once("\nFROM ").map(|(s, _)| s).unwrap_or(sql);
    let mut out = String::with_capacity(header.len());
    let bytes = header.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"fe")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if bytes[j..].starts_with(b".value") {
                out.push_str("FE.value");
                i = j + 6;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Exhaustive multi-version schema sweep over every 2-step and 3-step
/// scalar-prefixed `forEach` path in the R4 FHIR schema.
///
/// For each fusable path, selects a 2-step scalar-first child column on the
/// target focus type (the exact shape where `focus_version_ambiguous` toggles
/// `coalesce(array-first, plain)` vs plain JSON extraction) and asserts:
/// 1. The normalized `SELECT` projection is byte-identical between fused and
///    unfused compilation for EVERY path in the schema (catching both
///    Direction A and Direction B cross-version focus-ambiguity bugs).
/// 2. Whenever any step along the path differs in presence, FHIR type, or
///    cardinality across `enabled_fhir_versions()`, the entire compiled SQL
///    matches the unfused base plan byte for byte.
#[test]
fn scalar_foreach_multiversion_schema_sweep_matches_unfused_select_and_focus() {
    use std::collections::{BTreeMap, BTreeSet};

    let mut by_parent: BTreeMap<&'static str, Vec<(&'static str, &'static str, bool)>> =
        BTreeMap::new();
    let mut resource_types: BTreeSet<&'static str> = BTreeSet::new();
    for &(parent, field, ty, is_arr) in helios_fhir::r4::FIELD_TYPES {
        by_parent
            .entry(parent)
            .or_default()
            .push((field, ty, is_arr));
        if field == "meta" && ty == "Meta" {
            resource_types.insert(parent);
        }
    }

    // For a focus type `ty`, pick a 2-step scalar-first child column `c1.c2`
    // (or fallback `id`) that exposes `focus_version_ambiguous` in `SELECT`.
    let pick_probe_column = |ty: &str| -> String {
        if ty == "Extension" {
            return "valueCoding.code".to_string();
        }
        if let Some(fields) = by_parent.get(ty) {
            for &(f1, t1, arr1) in fields {
                if !arr1
                    && let Some(sub_fields) = by_parent.get(t1)
                    && let Some(&(f2, _, _)) = sub_fields.first()
                {
                    return format!("{f1}.{f2}");
                }
            }
            if let Some(&(f1, _, _)) = fields.first() {
                return f1.to_string();
            }
        }
        "id".to_string()
    };

    let step_is_uniform = |parent: &str, step: &str| -> Option<(&'static str, bool)> {
        let (r4_ty, r4_arr) = super::lookup_field_type(FhirVersion::R4, parent, step)?;
        for &ov in super::enabled_fhir_versions() {
            if ov == FhirVersion::R4 {
                continue;
            }
            match super::lookup_field_type(ov, parent, step) {
                Some((ot, oa)) if ot == r4_ty && oa == r4_arr => {}
                _ => return None,
            }
        }
        Some((r4_ty, r4_arr))
    };

    // Returns `(has_fusable_uniform_pair, non_uniform_steps)` for `steps` from `res`.
    let classify_steps = |res: &str, steps: &[&str]| -> (bool, Vec<(usize, String)>) {
        let mut cur = Some(res);
        let mut has_fusable_uniform_pair = false;
        let mut prev_uniform_scalar = false;
        let mut non_uniform = Vec::new();
        for (idx, &step) in steps.iter().enumerate() {
            if let Some(parent) = cur {
                if let Some((ty, is_arr)) = step_is_uniform(parent, step) {
                    if prev_uniform_scalar {
                        has_fusable_uniform_pair = true;
                    }
                    prev_uniform_scalar = !is_arr;
                    cur = Some(ty);
                } else {
                    non_uniform.push((idx, step.to_string()));
                    prev_uniform_scalar = false;
                    // Mirror `segment_type_in_scanned_versions`: a missing-in-other-version
                    // step keeps `cur` unambiguous, whereas a type mismatch stops fusion.
                    cur = super::lookup_field_type(FhirVersion::R4, parent, step).and_then(
                        |(r4_ty, _)| {
                            let ambiguous = super::enabled_fhir_versions().iter().any(|&ov| {
                                ov != FhirVersion::R4
                                    && matches!(
                                        super::lookup_field_type(ov, parent, step),
                                        Some((ot, _)) if ot != r4_ty
                                    )
                            });
                            (!ambiguous).then_some(r4_ty)
                        },
                    );
                }
            } else {
                prev_uniform_scalar = false;
            }
        }
        (has_fusable_uniform_pair, non_uniform)
    };

    let mut total_checked = 0usize;
    let mut total_fused = 0usize;
    let mut total_version_divergent = 0usize;
    let mut select_mismatches = Vec::new();
    let mut divergent_fused = Vec::new();

    for res in &resource_types {
        let Some(step1s) = by_parent.get(res) else {
            continue;
        };
        for &(f1, t1, arr1) in step1s {
            if arr1 || f1 == "meta" {
                continue;
            }
            let Some(step2s) = by_parent.get(t1) else {
                continue;
            };
            for &(f2, t2, arr2) in step2s {
                // 2-step scalar-prefixed path: `f1.f2`
                let paths: Vec<(Vec<&str>, &str)> = if !arr2 {
                    let mut v = vec![(vec![f1, f2], t2)];
                    if let Some(step3s) = by_parent.get(t2) {
                        for &(f3, t3, _) in step3s {
                            if f3 == "extension" || f3 == "coding" {
                                v.push((vec![f1, f2, f3], t3));
                            }
                        }
                    }
                    v
                } else {
                    vec![(vec![f1, f2], t2)]
                };

                for (steps, target_ty) in paths {
                    let path_str = steps.join(".");
                    let col_path = pick_probe_column(target_ty);
                    let view = with_id(
                        res,
                        json!({
                            "forEach": path_str,
                            "column": [{"name": "probe", "path": col_path}]
                        }),
                    );
                    let Ok(fused_compiled) = compile_view_definition_with_fusion(
                        &view,
                        SqlDialect::Postgres,
                        FhirVersion::R4,
                        false,
                        true,
                    ) else {
                        continue;
                    };
                    let unfused_compiled = compile_view_definition_dialect(
                        &view,
                        SqlDialect::Postgres,
                        FhirVersion::R4,
                    )
                    .expect("unfused compile");
                    assert!(
                        !unfused_compiled.sql.contains("jsonb_path_query_array("),
                        "default-off compile must not fuse {res}.{path_str}"
                    );

                    total_checked += 1;
                    if fused_compiled.sql != unfused_compiled.sql {
                        total_fused += 1;
                    }
                    let (has_uniform_pair, non_uniform_steps) = classify_steps(res, &steps);
                    if !non_uniform_steps.is_empty() {
                        total_version_divergent += 1;
                        if !has_uniform_pair && fused_compiled.sql != unfused_compiled.sql {
                            divergent_fused.push(format!("{res}.{path_str} (col {col_path})"));
                        }
                        // Even when a later uniform suffix fuses (e.g. `Account.partOf`
                        // unfused + uniform `display.extension`), no version-divergent
                        // step may ever appear inside a fused JSONB path array.
                        for (idx, step_name) in &non_uniform_steps {
                            if *idx + 1 < steps.len() {
                                let pair_needle =
                                    format!("'{{{},{}}}'", step_name, steps[*idx + 1]);
                                if fused_compiled.sql.contains(&pair_needle) {
                                    divergent_fused.push(format!(
                                        "{res}.{path_str} fused non-uniform step {pair_needle}"
                                    ));
                                }
                            }
                        }
                    }
                    let fused_sel = normalized_select_header(&fused_compiled.sql);
                    let unfused_sel = normalized_select_header(&unfused_compiled.sql);
                    if fused_sel != unfused_sel {
                        select_mismatches.push(format!(
                            "{res}.{path_str} (col {col_path}):\n  fused:   {fused_sel}\n  unfused: {unfused_sel}"
                        ));
                    }
                }
            }
        }
    }
    eprintln!(
        "schema sweep ({:?}): checked={total_checked} fused={total_fused} version_divergent={total_version_divergent}",
        super::enabled_fhir_versions()
    );

    assert!(
        total_checked >= 4_000,
        "expected >= 4000 fusable paths checked, got {total_checked}"
    );
    assert!(
        total_fused >= 1_000,
        "expected >= 1000 paths to fuse, got {total_fused}"
    );
    if super::enabled_fhir_versions().len() > 1 {
        assert!(
            total_version_divergent >= 40,
            "expected >= 40 version-divergent paths in multi-version build, got {total_version_divergent}"
        );
    }
    assert!(
        divergent_fused.is_empty(),
        "version-divergent paths must emit byte-identical unfused SQL ({} failed):\n{}",
        divergent_fused.len(),
        divergent_fused
            .into_iter()
            .take(20)
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        select_mismatches.is_empty(),
        "fused vs unfused SELECT header differed ({} mismatches):\n{}",
        select_mismatches.len(),
        select_mismatches
            .into_iter()
            .take(10)
            .collect::<Vec<_>>()
            .join("\n\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg16_scalar_foreach_fusion_matches_unfused_reference() {
    run_differential_parity_on_pg_tag("16-alpine").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg14_scalar_foreach_fusion_matches_unfused_reference() {
    run_differential_parity_on_pg_tag("14-alpine").await;
}
