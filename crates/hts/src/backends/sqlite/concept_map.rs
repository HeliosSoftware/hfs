//! SQLite implementation of [`ConceptMapOperations`].
//!
//! **`$translate`** is answered by [`crate::translate_engine`], the same
//! rules on every backend; this backend supplies its two reads, from
//! `concept_map_groups` and `concept_map_elements`
//! ([`super::translate_store`]).
//!
//! **`$closure`** maintains the closure tables clients keep on the server;
//! see [`super::closure_table`].

use crate::error::HtsError;
use crate::traits::ConceptMapOperations;
use crate::types::{
    ClosureRequest, ClosureResponse, MapGroupQuery, ResourceSearchQuery, StoredMap,
    StoredMapElement, TranslateRequest, TranslateResponse,
};
use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;

use super::SqliteTerminologyBackend;

// ── Trait impl ─────────────────────────────────────────────────────────────────

#[async_trait]
impl ConceptMapOperations for SqliteTerminologyBackend {
    async fn translate(
        &self,
        ctx: &TenantContext,
        req: TranslateRequest,
    ) -> Result<TranslateResponse, HtsError> {
        crate::translate_engine::translate(self, ctx, &req).await
    }

    async fn translate_all(
        &self,
        ctx: &TenantContext,
        requests: Vec<TranslateRequest>,
    ) -> Result<Vec<TranslateResponse>, HtsError> {
        crate::translate_engine::translate_all(self, ctx, &requests).await
    }

    async fn value_sets_resolvable(
        &self,
        _ctx: &TenantContext,
        urls: &[String],
    ) -> Result<Vec<String>, HtsError> {
        let pool = self.pool().clone();
        let urls = serde_json::to_string(urls)
            .map_err(|e| HtsError::Internal(format!("value set URLs: {e}")))?;
        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            super::translate_store::value_sets_resolvable(&conn, &urls)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn translate_maps(
        &self,
        _ctx: &TenantContext,
        query: MapGroupQuery,
    ) -> Result<Vec<StoredMap>, HtsError> {
        let pool = self.pool().clone();
        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            super::translate_store::maps(&conn, &query)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn translate_elements(
        &self,
        _ctx: &TenantContext,
        system: &str,
        code: &str,
        reverse: bool,
        map_id: Option<&str>,
    ) -> Result<Vec<StoredMapElement>, HtsError> {
        let pool = self.pool().clone();
        let (system, code, map_id) = (
            system.to_owned(),
            code.to_owned(),
            map_id.map(str::to_owned),
        );
        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            super::translate_store::elements(&conn, &system, &code, reverse, map_id.as_deref())
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn closure(
        &self,
        _ctx: &TenantContext,
        req: ClosureRequest,
    ) -> Result<ClosureResponse, HtsError> {
        let pool = self.pool().clone();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            super::closure_table::closure_sync(&conn, &req)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn count(
        &self,
        _ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        self.count_search_matches("concept_maps", query).await
    }

    /// Search ConceptMap resources by query parameters.
    ///
    /// `url`, `version`, and `status` use exact matching. `name` and `title`
    /// use normalized FHIR prefix matching by default and support `:contains`
    /// and `:exact`. Multiple populated fields are ANDed.
    async fn search(
        &self,
        _ctx: &TenantContext,
        mut query: ResourceSearchQuery,
    ) -> Result<Vec<serde_json::Value>, HtsError> {
        let string_search = crate::string_search::ResourceStringSearch::new(&query);
        if string_search.is_empty() {
            query.name = None;
            query.title = None;
        }
        let pool = self.pool().clone();

        super::request_blocking(move || {
            let mut conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;

            if !string_search.is_empty() {
                return super::search_resources(
                    &mut conn,
                    "concept_maps",
                    "ConceptMap",
                    query,
                    string_search,
                    false,
                );
            }

            let limit = i64::from(query.count.unwrap_or(20));
            let offset = i64::from(query.offset.unwrap_or(0));

            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, url, version, name, title, status, resource_json
                     FROM concept_maps
                     WHERE (?1 IS NULL OR url = ?1)
                       AND (?2 IS NULL OR version = ?2)
                       AND (?3 IS NULL OR name = ?3)
                       AND (?4 IS NULL OR title = ?4)
                       AND (?5 IS NULL OR status = ?5)
                     ORDER BY created_at
                     LIMIT ?6 OFFSET ?7",
                )
                .map_err(|e| HtsError::StorageError(e.to_string()))?;

            let rows = stmt
                .query_map(
                    rusqlite::params![
                        query.url,
                        query.version,
                        query.name,
                        query.title,
                        query.status,
                        limit,
                        offset
                    ],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .map_err(|e| HtsError::StorageError(e.to_string()))?;

            let mut results = Vec::new();
            for row in rows {
                let (id, url, version, name, title, status, resource_json) =
                    row.map_err(|e| HtsError::StorageError(e.to_string()))?;

                let resource = resource_json
                    .and_then(|j| serde_json::from_str(&j).ok())
                    .unwrap_or_else(|| {
                        super::code_system::build_synthetic_resource(
                            "ConceptMap",
                            &id,
                            &url,
                            version.as_deref(),
                            name.as_deref(),
                            title.as_deref(),
                            &status,
                        )
                    });
                results.push(resource);
            }
            Ok(results)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::error::HtsError;
    use crate::traits::ConceptMapOperations;
    use crate::types::TranslateRequest;
    use helios_persistence::tenant::TenantContext;

    /// Seed helper: creates a code system, concepts, hierarchy, a concept map,
    /// and concept map elements for testing $translate.
    fn seed_db(backend: &SqliteTerminologyBackend) {
        let conn = backend.pool().get().unwrap();
        conn.execute_batch(
            "-- Source code system
             INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('cs-src', 'http://example.org/src', '1.0', 'Source CS',
                     'active', 'complete', '2024-01-01', '2024-01-01');

             -- Target code system
             INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('cs-tgt', 'http://example.org/tgt', '1.0', 'Target CS',
                     'active', 'complete', '2024-01-01', '2024-01-01');

             -- Source concepts with hierarchy: A → B → C
             INSERT INTO concepts (id, system_id, code, display)
             VALUES (1, 'cs-src', 'A', 'Alpha'),
                    (2, 'cs-src', 'B', 'Beta'),
                    (3, 'cs-src', 'C', 'Gamma'),
                    (4, 'cs-src', 'D', 'Delta');

             INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
             VALUES ('cs-src', 'A', 'B'),
                    ('cs-src', 'B', 'C');

             -- Target concepts
             INSERT INTO concepts (id, system_id, code, display)
             VALUES (10, 'cs-tgt', 'X', 'X Display'),
                    (11, 'cs-tgt', 'Y', 'Y Display'),
                    (12, 'cs-tgt', 'Z', 'Z Display');

             -- ConceptMap: src → tgt
             INSERT INTO concept_maps
                 (id, url, version, source_uri, target_uri, status, created_at)
             VALUES ('cm1', 'http://example.org/cm', '1.0',
                     'http://example.org/src', 'http://example.org/tgt',
                     'active', '2024-01-01');

             -- Mappings: A→X (equivalent), B→Y (wider), B→Z (narrower)
             INSERT INTO concept_map_elements
                 (map_id, source_system, source_code, target_system, target_code, equivalence)
             VALUES ('cm1', 'http://example.org/src', 'A', 'http://example.org/tgt', 'X', 'equivalent'),
                    ('cm1', 'http://example.org/src', 'B', 'http://example.org/tgt', 'Y', 'wider'),
                    ('cm1', 'http://example.org/src', 'B', 'http://example.org/tgt', 'Z', 'narrower');",
        )
        .unwrap();
    }

    // ── $translate ─────────────────────────────────────────────────────────────

    /// A code mapped to more targets than an answer may hold is refused, and
    /// one mapped to exactly as many is answered in full.
    #[tokio::test]
    async fn translate_refuses_more_matches_than_the_limit() {
        use crate::backends::MAX_TRANSLATE_MATCHES;
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);
        backend
            .pool()
            .get()
            .unwrap()
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i <= ?1)
                 INSERT INTO concept_map_elements
                     (map_id, source_system, source_code, target_system, target_code, equivalence)
                 SELECT 'cm1', 'http://example.org/src', 'FULL', 'http://example.org/tgt',
                        'T' || i, 'equivalent' FROM n WHERE i <= ?1
                 UNION ALL
                 SELECT 'cm1', 'http://example.org/src', 'OVER', 'http://example.org/tgt',
                        'T' || i, 'equivalent' FROM n",
                [MAX_TRANSLATE_MATCHES],
            )
            .unwrap();
        for url in [None, Some("http://example.org/cm".to_string())] {
            let translate = |code: &str| {
                let req = TranslateRequest {
                    system: Some("http://example.org/src".into()),
                    code: code.into(),
                    url: url.clone(),
                    ..Default::default()
                };
                let backend = &backend;
                async move { backend.translate(&TenantContext::system(), req).await }
            };
            let full = translate("FULL").await.unwrap();
            assert_eq!(full.matches.len(), MAX_TRANSLATE_MATCHES);
            let over = translate("OVER").await;
            assert!(matches!(over, Err(HtsError::TooCostly(_))), "{over:?}");
        }
    }

    /// The groups read to find the maps are bounded, for a named map and for
    /// maps the server finds, and as many as the limit are read in full.
    #[tokio::test]
    async fn translate_refuses_more_groups_than_the_limit() {
        use crate::backends::MAX_TRANSLATE_GROUPS;
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let add_groups = |from: usize, to: usize| {
            backend
                .pool()
                .get()
                .unwrap()
                .execute(
                    "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
                     INSERT INTO concept_map_groups (map_id, source_system, target_system)
                     SELECT 'wide', 'http://example.org/wide', 'http://example.org/t' || i FROM n",
                    [from, to],
                )
                .unwrap();
        };
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO concept_maps (id, url, version, status, created_at, groups_indexed)
                 VALUES ('wide', 'http://example.org/cm-wide', '1.0', 'active', '2024-01-01', 1);
                 INSERT INTO concept_map_elements
                     (map_id, source_system, source_code, target_system, target_code, equivalence)
                 VALUES ('wide', 'http://example.org/wide', 'A', 'http://example.org/t7', 'X',
                         'equivalent');",
            )
            .unwrap();
        let translate = |url: Option<&str>| {
            let req = TranslateRequest {
                system: Some("http://example.org/wide".into()),
                code: "A".into(),
                url: url.map(str::to_owned),
                ..Default::default()
            };
            let backend = &backend;
            async move { backend.translate(&TenantContext::system(), req).await }
        };
        let urls = [None, Some("http://example.org/cm-wide")];
        add_groups(1, MAX_TRANSLATE_GROUPS);
        for url in urls {
            assert_eq!(translate(url).await.unwrap().matches.len(), 1);
        }
        add_groups(MAX_TRANSLATE_GROUPS + 1, MAX_TRANSLATE_GROUPS + 1);
        for url in urls {
            match translate(url).await {
                Err(HtsError::TooCostly(text)) => assert!(text.contains("groups"), "{text}"),
                other => panic!("{other:?}"),
            }
        }
    }

    /// The element rows read for one code are bounded, also when none but
    /// one of them is of a group that applies and gives a match.
    #[tokio::test]
    async fn translate_refuses_more_mappings_than_the_limit() {
        use crate::backends::MAX_TRANSLATE_ROWS;
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO concept_maps (id, url, version, status, created_at, groups_indexed)
                 VALUES ('deep', 'http://example.org/cm-deep', '1.0', 'active', '2024-01-01', 1);
                 INSERT INTO concept_map_groups (map_id, source_system, target_system)
                 VALUES ('deep', 'http://example.org/src', 'http://example.org/tgt');
                 INSERT INTO concept_map_elements
                     (map_id, source_system, source_code, target_system, target_code, equivalence)
                 VALUES ('deep', 'http://example.org/src', 'FULL', 'http://example.org/tgt', 'X',
                         'equivalent');
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n
                                          WHERE i <= {MAX_TRANSLATE_ROWS})
                 INSERT INTO concept_map_elements
                     (map_id, source_system, source_code, target_system, target_code, equivalence)
                 SELECT 'deep', 'http://example.org/src', 'FULL', 'http://example.org/no-group',
                        'T' || i, 'equivalent' FROM n WHERE i < {MAX_TRANSLATE_ROWS}
                 UNION ALL
                 SELECT 'deep', 'http://example.org/src', 'OVER', 'http://example.org/no-group',
                        'T' || i, 'equivalent' FROM n;"
            ))
            .unwrap();
        for url in [None, Some("http://example.org/cm-deep".to_string())] {
            let translate = |code: &str| {
                let req = TranslateRequest {
                    system: Some("http://example.org/src".into()),
                    code: code.into(),
                    url: url.clone(),
                    ..Default::default()
                };
                let backend = &backend;
                async move { backend.translate(&TenantContext::system(), req).await }
            };
            assert_eq!(translate("FULL").await.unwrap().matches.len(), 1);
            match translate("OVER").await {
                Err(HtsError::TooCostly(text)) => assert!(text.contains("mappings"), "{text}"),
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn translate_direct_mapping_returns_result() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);

        let ctx = TenantContext::system();
        let req = TranslateRequest {
            system: Some("http://example.org/src".into()),
            code: "A".into(),
            ..Default::default()
        };

        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(resp.result, "Expected result=true");
        assert_eq!(resp.matches.len(), 1);
        assert_eq!(resp.matches[0].concept_code, "X");
        assert_eq!(resp.matches[0].equivalence, "equivalent");
        // The translate query no longer joins the `concepts` table for
        // display lookups — IG fixtures expect bare {system, code} Codings.
        assert_eq!(resp.matches[0].concept_display, None);
        assert_eq!(
            resp.matches[0].source.as_deref(),
            Some("http://example.org/cm")
        );
    }

    #[tokio::test]
    async fn translate_multiple_targets() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);

        let ctx = TenantContext::system();
        let req = TranslateRequest {
            system: Some("http://example.org/src".into()),
            code: "B".into(),
            ..Default::default()
        };

        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(resp.result);
        assert_eq!(resp.matches.len(), 2, "B maps to Y and Z");

        let codes: Vec<&str> = resp
            .matches
            .iter()
            .map(|m| m.concept_code.as_str())
            .collect();
        assert!(codes.contains(&"Y"));
        assert!(codes.contains(&"Z"));
    }

    #[tokio::test]
    async fn translate_no_match_returns_false() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);

        let ctx = TenantContext::system();
        let req = TranslateRequest {
            system: Some("http://example.org/src".into()),
            code: "D".into(), // D has no mapping
            ..Default::default()
        };

        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(!resp.result, "Expected result=false for unmapped code");
        assert!(resp.matches.is_empty());
        assert!(resp.message.is_some());
    }

    #[tokio::test]
    async fn translate_filtered_by_map_url() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);

        let ctx = TenantContext::system();
        // Filter by the known map URL — should still find A→X.
        let req = TranslateRequest {
            url: Some("http://example.org/cm".into()),
            system: Some("http://example.org/src".into()),
            code: "A".into(),
            ..Default::default()
        };
        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(resp.result);
        assert_eq!(resp.matches[0].concept_code, "X");

        // A map URL that is not stored is an answer with the reason, not an
        // error (#4129; it was `NotFound`).
        let req_bad = TranslateRequest {
            url: Some("http://unknown.org/cm".into()),
            system: Some("http://example.org/src".into()),
            code: "A".into(),
            ..Default::default()
        };
        let answer = backend.translate(&ctx, req_bad).await.unwrap();
        assert!(!answer.result);
        assert!(answer.matches.is_empty());
        assert_eq!(answer.issues.len(), 1);
        assert_eq!(answer.issues[0].message_id, "TRANSLATE_CONCEPTMAP_UNKNOWN");
    }

    #[tokio::test]
    async fn translate_reverse_finds_source() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);

        let ctx = TenantContext::system();
        // Reverse: given target code X (in target system), find source code A.
        let req = TranslateRequest {
            system: Some("http://example.org/tgt".into()),
            code: "X".into(),
            reverse: true,
            ..Default::default()
        };

        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(resp.result);
        assert_eq!(resp.matches.len(), 1);
        // `concept_*` reflects the target side of the matched element
        // (the supplied target code), `source_*` reflects the source side
        // (the resolved source code) — see TranslateRow doc comment.
        assert_eq!(resp.matches[0].concept_code, "X");
        assert_eq!(resp.matches[0].concept_system, "http://example.org/tgt");
        assert_eq!(resp.matches[0].source_code.as_deref(), Some("A"));
        assert_eq!(
            resp.matches[0].source_system.as_deref(),
            Some("http://example.org/src")
        );
    }

    #[tokio::test]
    async fn translate_code_only_no_system_filter() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);

        let ctx = TenantContext::system();
        // A code without a code system: the map the request names says
        // which code system it is in.
        let req = TranslateRequest {
            url: Some("http://example.org/cm".into()),
            code: "A".into(),
            ..Default::default()
        };

        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(resp.result);
        assert_eq!(resp.matches[0].concept_code, "X");
        assert_eq!(
            resp.matches[0].source_system.as_deref(),
            Some("http://example.org/src")
        );

        // Without a map either, the code names no concept (#4129; before,
        // every map was searched for the code, whatever its code system).
        let req = TranslateRequest {
            code: "A".into(),
            ..Default::default()
        };
        let err = backend.translate(&ctx, req).await.unwrap_err();
        assert!(matches!(err, crate::error::HtsError::InvalidRequest(_)));
    }

    /// `target_system` filter restricts the result side, not just the request.
    /// Without a candidate map matching the requested target system, no
    /// matches should be returned.
    #[tokio::test]
    async fn translate_filtered_by_target_system_no_match() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);

        let ctx = TenantContext::system();
        let req = TranslateRequest {
            system: Some("http://example.org/src".into()),
            target_system: Some("http://nope.example.org/cs".into()),
            code: "A".into(),
            ..Default::default()
        };

        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(!resp.result);
    }

    /// Reverse via R5 `target_code` returns the source-side Coding fields and
    /// uses `target_system` as the lookup-side restriction.
    #[tokio::test]
    async fn translate_reverse_via_target_code_returns_source_fields() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);

        let ctx = TenantContext::system();
        let req = TranslateRequest {
            // R5-style: sourceSystem narrows source side; targetCode/system
            // identify the code being reverse-translated.
            system: Some("http://example.org/src".into()),
            target_system: Some("http://example.org/tgt".into()),
            target_code: Some("X".into()),
            // `code` left empty intentionally (driven by `target_code`).
            code: String::new(),
            ..Default::default()
        };

        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(resp.result);
        assert_eq!(resp.matches.len(), 1);
        // `concept_*` is the target side (X in tgt CS) — matches the supplied
        // targetCode. `source_*` is the source side (A in src CS) — the
        // resolved code from the reverse lookup.
        assert_eq!(resp.matches[0].concept_code, "X");
        assert_eq!(resp.matches[0].concept_system, "http://example.org/tgt");
        assert_eq!(resp.matches[0].source_code.as_deref(), Some("A"));
        assert_eq!(
            resp.matches[0].source_system.as_deref(),
            Some("http://example.org/src")
        );
        // Map version is included so handlers can build originMap canonicals.
        assert_eq!(resp.matches[0].map_version.as_deref(), Some("1.0"));
    }

    /// Without `url`, an owner-ranked map hides the targets of unknown-ranked
    /// maps, and a map with no stored rank counts as unknown (#3225).
    #[tokio::test]
    async fn translate_without_url_answers_from_the_strongest_rank() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        seed_db(&backend);
        let add_map = |id: &str, rank: Option<i32>, target: &str| {
            let conn = backend.pool().get().unwrap();
            conn.execute(
                "INSERT INTO concept_maps (id, url, status, created_at, authority_rank)
                 VALUES (?1, ?2, 'active', '2024-01-01', ?3)",
                rusqlite::params![id, format!("http://example.org/{id}"), rank],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO concept_map_elements
                     (map_id, source_system, source_code, target_system, target_code, equivalence)
                 VALUES (?1, 'http://example.org/src', 'A', 'http://example.org/tgt', ?2, 'equivalent')",
                rusqlite::params![id, target],
            )
            .unwrap();
        };
        let ctx = TenantContext::system();
        let translate = |url: Option<&str>| {
            let req = TranslateRequest {
                url: url.map(String::from),
                system: Some("http://example.org/src".into()),
                code: "A".into(),
                ..Default::default()
            };
            let backend = &backend;
            let ctx = &ctx;
            async move {
                let mut codes: Vec<String> = backend
                    .translate(ctx, req)
                    .await
                    .unwrap()
                    .matches
                    .into_iter()
                    .map(|m| m.concept_code)
                    .collect();
                codes.sort();
                codes
            }
        };

        // cm1 (seeded without a rank) and an unknown-ranked map: both answer.
        add_map("cm-unknown", Some(1), "U");
        assert_eq!(translate(None).await, ["U", "X"]);

        add_map("cm-owner", Some(0), "W");
        assert_eq!(translate(None).await, ["W"]);
        assert_eq!(translate(Some("http://example.org/cm")).await, ["X"]);
        assert_eq!(
            translate(Some("http://example.org/cm-unknown")).await,
            ["U"]
        );
    }

    // ── Integration: import Bundle → $translate end-to-end ────────────────────

    #[tokio::test]
    async fn translate_after_bundle_import() {
        use crate::import::BundleImportBackend;

        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();

        // Bundle with source CS, target CS, and a ConceptMap linking them.
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                {
                    "resource": {
                        "resourceType": "CodeSystem",
                        "id": "cs-alpha",
                        "url": "http://bundle-test.org/src",
                        "name": "SourceCS",
                        "status": "active",
                        "content": "complete",
                        "concept": [
                            {"code": "100", "display": "Hundred"}
                        ]
                    }
                },
                {
                    "resource": {
                        "resourceType": "CodeSystem",
                        "id": "cs-beta",
                        "url": "http://bundle-test.org/tgt",
                        "name": "TargetCS",
                        "status": "active",
                        "content": "complete",
                        "concept": [
                            {"code": "200", "display": "Two Hundred"}
                        ]
                    }
                },
                {
                    "resource": {
                        "resourceType": "ConceptMap",
                        "id": "cm-bundle",
                        "url": "http://bundle-test.org/cm",
                        "name": "TestCM",
                        "status": "active",
                        "group": [
                            {
                                "source": "http://bundle-test.org/src",
                                "target": "http://bundle-test.org/tgt",
                                "element": [
                                    {
                                        "code": "100",
                                        "target": [
                                            {
                                                "code": "200",
                                                "equivalence": "equivalent"
                                            }
                                        ]
                                    }
                                ]
                            }
                        ]
                    }
                }
            ]
        });

        let bundle_bytes = serde_json::to_vec(&bundle).unwrap();
        let stats = backend.import_bundle(&ctx, &bundle_bytes).await.unwrap();
        assert_eq!(stats.code_systems, 2);
        assert_eq!(stats.concept_maps, 1);

        // Now translate 100 → 200.
        let req = TranslateRequest {
            system: Some("http://bundle-test.org/src".into()),
            code: "100".into(),
            ..Default::default()
        };

        let resp = backend.translate(&ctx, req).await.unwrap();
        assert!(resp.result);
        assert_eq!(resp.matches.len(), 1);
        assert_eq!(resp.matches[0].concept_code, "200");
        assert_eq!(resp.matches[0].equivalence, "equivalent");
    }
}
