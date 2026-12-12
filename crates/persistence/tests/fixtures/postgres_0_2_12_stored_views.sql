-- Database objects installed by HFS 0.2.12's PostgreSQL stored ViewDefinition
-- tables feature (commits 8c5df5919 and ace3b7ce7). Applied on top of an
-- schema initialized at the current SCHEMA_VERSION to test forward cleanup
-- on startup.

CREATE SCHEMA IF NOT EXISTS hfs_sof_views;

CREATE TABLE IF NOT EXISTS sof_stored_views (
    view_key BIGSERIAL PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    view_id TEXT NOT NULL,
    resource_type TEXT NOT NULL,
    definition_key TEXT NOT NULL,
    fhir_version TEXT NOT NULL,
    sql_fingerprint TEXT NOT NULL,
    columns JSONB NOT NULL,
    table_name TEXT,
    status TEXT NOT NULL,
    error TEXT,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, view_id)
);

CREATE INDEX IF NOT EXISTS idx_sof_stored_views_type
    ON sof_stored_views (tenant_id, resource_type);
CREATE INDEX IF NOT EXISTS idx_sof_stored_views_definition
    ON sof_stored_views (tenant_id, definition_key);

CREATE TABLE IF NOT EXISTS sof_stored_view_pending (
    view_key BIGINT NOT NULL,
    rid TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sof_stored_view_pending
    ON sof_stored_view_pending (view_key);

CREATE TABLE IF NOT EXISTS sof_stored_view_stale (
    stale_id BIGSERIAL PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    resource_type TEXT NOT NULL,
    noted_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX IF NOT EXISTS idx_sof_stored_view_stale
    ON sof_stored_view_stale (tenant_id, resource_type);

CREATE TABLE hfs_sof_views."v1_1700000000000" (
    rid text NOT NULL,
    c0 text,
    c1 text
);

CREATE INDEX ON hfs_sof_views."v1_1700000000000" (rid);

CREATE FUNCTION hfs_sof_views."v1_1700000000000_maintain"(text[]) RETURNS void
LANGUAGE plpgsql AS $hfs_view$
BEGIN
    WITH removed AS (
        DELETE FROM hfs_sof_views."v1_1700000000000"
         WHERE rid = ANY($1::text[])
    )
    INSERT INTO hfs_sof_views."v1_1700000000000" (rid, c0, c1)
    SELECT r.id, r.id, r.data->>'gender'
      FROM resources r
     WHERE r.tenant_id = 'default'
       AND r.resource_type = 'Patient'
       AND NOT r.is_deleted
       AND r.id = ANY($1::text[]);
END
$hfs_view$;

INSERT INTO hfs_sof_views."v1_1700000000000" (rid, c0, c1)
VALUES ('seed-patient', 'seed-patient', 'female');

INSERT INTO sof_stored_views (
    tenant_id, view_id, resource_type, definition_key, fhir_version,
    sql_fingerprint, columns, table_name, status, error
)
VALUES (
    'default', 'patient-demographics', 'Patient',
    'http://example.org/ViewDefinition/patient-demographics', '4.0',
    'deadbeef', '["id", "gender"]'::jsonb, 'v1_1700000000000', 'ready', NULL
);

INSERT INTO sof_stored_view_pending (view_key, rid)
SELECT view_key, 'pending-patient'
  FROM sof_stored_views
 WHERE tenant_id = 'default' AND view_id = 'patient-demographics';

INSERT INTO sof_stored_view_stale (tenant_id, resource_type)
VALUES ('default', 'Observation');

CREATE OR REPLACE FUNCTION hfs_sof_views_maintain() RETURNS trigger
LANGUAGE plpgsql AS $hfs$
DECLARE
    v record;
    ids text[];
BEGIN
    IF EXISTS (SELECT 1 FROM hfs_changed c
                WHERE c.resource_type = 'ViewDefinition') THEN
        PERFORM pg_notify('hfs_sof_views', '');
    END IF;
    IF NOT EXISTS (SELECT 1 FROM sof_stored_views
                    WHERE status IN ('building', 'catchup', 'ready')) THEN
        RETURN NULL;
    END IF;
    IF current_setting('hfs.sof_views_defer', true) = 'on' THEN
        INSERT INTO sof_stored_view_stale (tenant_id, resource_type)
        SELECT DISTINCT c.tenant_id, c.resource_type
          FROM hfs_changed c
         WHERE EXISTS (SELECT 1 FROM sof_stored_views s
                        WHERE s.tenant_id = c.tenant_id
                          AND s.resource_type = c.resource_type
                          AND s.status IN ('building', 'catchup', 'ready'))
           AND NOT EXISTS (SELECT 1 FROM sof_stored_view_stale d
                            WHERE d.tenant_id = c.tenant_id
                              AND d.resource_type = c.resource_type
                              AND d.xmin = pg_current_xact_id()::xid);
        RETURN NULL;
    END IF;
    FOR v IN
        SELECT s.view_key, s.tenant_id, s.resource_type, s.status, s.table_name
          FROM sof_stored_views s
         WHERE s.status IN ('building', 'catchup', 'ready')
           AND (s.tenant_id, s.resource_type) IN
               (SELECT DISTINCT c.tenant_id, c.resource_type FROM hfs_changed c)
    LOOP
        SELECT array_agg(c.id) INTO ids
          FROM hfs_changed c
         WHERE c.tenant_id = v.tenant_id AND c.resource_type = v.resource_type;
        IF v.status = 'building' THEN
            INSERT INTO sof_stored_view_pending (view_key, rid)
            SELECT v.view_key, unnest(ids);
        ELSE
            BEGIN
                EXECUTE format('SELECT hfs_sof_views.%I($1)', v.table_name || '_maintain')
                  USING ids;
            EXCEPTION WHEN OTHERS THEN
                UPDATE sof_stored_views
                   SET status = 'failed', error = SQLERRM, updated_at = now()
                 WHERE view_key = v.view_key
                   AND status = v.status
                   AND table_name IS NOT DISTINCT FROM v.table_name;
            END;
        END IF;
    END LOOP;
    RETURN NULL;
END
$hfs$;

CREATE OR REPLACE FUNCTION hfs_sof_views_truncated() RETURNS trigger
LANGUAGE plpgsql AS $hfs$
BEGIN
    INSERT INTO sof_stored_view_stale (tenant_id, resource_type)
    SELECT DISTINCT tenant_id, resource_type FROM sof_stored_views
     WHERE status IN ('building', 'catchup', 'ready');
    RETURN NULL;
END
$hfs$;

CREATE TRIGGER hfs_sof_views_insert AFTER INSERT ON resources
    REFERENCING NEW TABLE AS hfs_changed
    FOR EACH STATEMENT EXECUTE FUNCTION hfs_sof_views_maintain();

CREATE TRIGGER hfs_sof_views_update AFTER UPDATE ON resources
    REFERENCING NEW TABLE AS hfs_changed
    FOR EACH STATEMENT EXECUTE FUNCTION hfs_sof_views_maintain();

CREATE TRIGGER hfs_sof_views_delete AFTER DELETE ON resources
    REFERENCING OLD TABLE AS hfs_changed
    FOR EACH STATEMENT EXECUTE FUNCTION hfs_sof_views_maintain();

CREATE TRIGGER hfs_sof_views_truncate AFTER TRUNCATE ON resources
    FOR EACH STATEMENT EXECUTE FUNCTION hfs_sof_views_truncated();
