//! PostgreSQL connections over TLS against a real server (#2746).
//!
//! Before #2746 every connection was cleartext whatever `sslmode` said. This
//! starts a server with TLS on (the Debian image's snakeoil certificate, which
//! no CA signs) and checks, from the server's own `pg_stat_ssl`, that each mode
//! encrypts or not as libpq would, and that the verify modes refuse a
//! certificate they cannot trust.
//!
//! `channel_binding=require` (#2764) is checked against the same server,
//! which authenticates with SCRAM, and against one whose `pg_hba` says
//! `trust`.

use std::path::PathBuf;

use helios_persistence::backends::postgres::{
    PostgresBackend, PostgresChannelBinding, PostgresConfig, PostgresSslMode, PostgresTlsSettings,
};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio::sync::OnceCell;

struct TlsPg {
    host: String,
    port: u16,
    _container: testcontainers::ContainerAsync<Postgres>,
}

static TLS_PG: OnceCell<TlsPg> = OnceCell::const_new();

async fn tls_pg() -> &'static TlsPg {
    TLS_PG
        .get_or_init(|| start_tls_pg(Postgres::default()))
        .await
}

async fn start_tls_pg(image: Postgres) -> TlsPg {
    let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
    // The Debian image (not alpine) ships the snakeoil pair, readable by
    // the postgres user through the ssl-cert group.
    let container = super::container_cleanup::with_cleanup_label(
        image
            .with_tag("16")
            .with_label("github.run_id", &run_id)
            .with_cmd([
                "postgres",
                "-c",
                "ssl=on",
                "-c",
                "ssl_cert_file=/etc/ssl/certs/ssl-cert-snakeoil.pem",
                "-c",
                "ssl_key_file=/etc/ssl/private/ssl-cert-snakeoil.key",
            ]),
    )
    .start()
    .await
    .expect("Failed to start PostgreSQL container with TLS");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("Failed to get host port");
    let host = container
        .get_host()
        .await
        .expect("Failed to get host")
        .to_string();
    TlsPg {
        host,
        port,
        _container: container,
    }
}

fn fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pg_tls")
        .join(name)
        .display()
        .to_string()
}

fn config(pg: &TlsPg, settings: &PostgresTlsSettings) -> PostgresConfig {
    PostgresConfig {
        host: pg.host.clone(),
        port: pg.port,
        dbname: "postgres".to_string(),
        user: "postgres".to_string(),
        password: Some("postgres".to_string()),
        max_connections: 2,
        ssl_mode: settings.mode,
        ssl_root_cert: settings.root_cert.clone(),
        ssl_cert: settings.cert.clone(),
        ssl_key: settings.key.clone(),
        channel_binding: settings.channel_binding,
        ..Default::default()
    }
}

/// Whether a connection made with `settings`' connector is encrypted, as the
/// server reports it.
async fn encrypted(pg: &TlsPg, settings: &PostgresTlsSettings) -> Result<bool, String> {
    let mut pg_config = tokio_postgres::Config::new();
    pg_config
        .host(&pg.host)
        .port(pg.port)
        .dbname("postgres")
        .user("postgres")
        .password("postgres")
        .ssl_mode(match settings.mode {
            PostgresSslMode::Disable => tokio_postgres::config::SslMode::Disable,
            PostgresSslMode::Allow | PostgresSslMode::Prefer => {
                tokio_postgres::config::SslMode::Prefer
            }
            _ => tokio_postgres::config::SslMode::Require,
        })
        .channel_binding(settings.channel_binding.driver_mode());
    let (client, connection) = pg_config
        .connect(settings.connector()?)
        .await
        .map_err(|e| format!("{e:?}"))?;
    tokio::spawn(connection);
    let row = client
        .query_one(
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
            &[],
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(row.get(0))
}

#[tokio::test]
async fn postgres_integration_tls_modes_encrypt_as_libpq_would() {
    let pg = tls_pg().await;
    for (mode, expect_tls) in [
        (PostgresSslMode::Disable, false),
        (PostgresSslMode::Allow, true),
        (PostgresSslMode::Prefer, true),
        (PostgresSslMode::Require, true),
    ] {
        let settings = PostgresTlsSettings {
            mode,
            ..Default::default()
        };
        assert_eq!(
            encrypted(pg, &settings).await.unwrap(),
            expect_tls,
            "sslmode={}",
            mode.as_str()
        );
        // The backend's own pool connects with the same settings.
        PostgresBackend::new(config(pg, &settings))
            .await
            .unwrap_or_else(|e| panic!("sslmode={}: {e}", mode.as_str()));
    }
}

#[tokio::test]
async fn postgres_integration_verify_modes_refuse_an_untrusted_certificate() {
    let pg = tls_pg().await;
    // The snakeoil certificate is self-signed; the fixture CA did not sign it.
    for mode in [
        PostgresSslMode::Require,
        PostgresSslMode::VerifyCa,
        PostgresSslMode::VerifyFull,
    ] {
        let settings = PostgresTlsSettings {
            mode,
            root_cert: Some(fixture("ca.pem")),
            ..Default::default()
        };
        let err = encrypted(pg, &settings).await.unwrap_err();
        assert!(
            err.contains("UnknownIssuer"),
            "sslmode={}: {err}",
            mode.as_str()
        );
        let Err(err) = PostgresBackend::new(config(pg, &settings)).await else {
            panic!(
                "sslmode={} accepted an untrusted certificate",
                mode.as_str()
            );
        };
        let text = err.to_string();
        assert!(
            text.contains("connection failed to postgres") && text.contains("UnknownIssuer"),
            "sslmode={}: {text}",
            mode.as_str()
        );
    }
}

#[tokio::test]
async fn postgres_integration_channel_binding_require_connects_with_scram_over_tls() {
    let pg = tls_pg().await;
    for mode in [PostgresSslMode::Prefer, PostgresSslMode::Require] {
        let settings = PostgresTlsSettings {
            mode,
            channel_binding: PostgresChannelBinding::Require,
            ..Default::default()
        };
        assert!(
            encrypted(pg, &settings).await.unwrap(),
            "sslmode={}",
            mode.as_str()
        );
        PostgresBackend::new(config(pg, &settings))
            .await
            .unwrap_or_else(|e| panic!("sslmode={}: {e}", mode.as_str()));
    }
}

#[tokio::test]
async fn postgres_integration_channel_binding_require_refuses_trust_authentication() {
    let pg = start_tls_pg(Postgres::default().with_host_auth()).await;
    let with = |channel_binding| PostgresTlsSettings {
        mode: PostgresSslMode::Require,
        channel_binding,
        ..Default::default()
    };

    // The server is reachable over TLS and lets anyone in.
    let prefer = with(PostgresChannelBinding::Prefer);
    assert!(encrypted(&pg, &prefer).await.unwrap());
    PostgresBackend::new(config(&pg, &prefer))
        .await
        .unwrap_or_else(|e| panic!("channel_binding=prefer: {e}"));

    let require = with(PostgresChannelBinding::Require);
    let err = encrypted(&pg, &require).await.unwrap_err();
    assert!(err.contains("server did not use channel binding"), "{err}");
    let Err(err) = PostgresBackend::new(config(&pg, &require)).await else {
        panic!("channel_binding=require accepted trust authentication");
    };
    let text = err.to_string();
    assert!(
        text.contains("connection failed to postgres")
            && text.contains("server did not use channel binding")
            && text.contains("channel_binding=require needs"),
        "{text}"
    );
}

#[tokio::test]
async fn postgres_integration_sof_cancel_over_tls_require() {
    use helios_fhir::FhirVersion;
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::core::sof_runner::{
        NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder, ViewFilters,
    };
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use serde_json::json;

    let pg = tls_pg().await;
    let settings = PostgresTlsSettings {
        mode: PostgresSslMode::Require,
        channel_binding: PostgresChannelBinding::Require,
        ..Default::default()
    };
    assert!(
        encrypted(pg, &settings).await.unwrap(),
        "test server must negotiate TLS under sslmode=require"
    );

    let backend = PostgresBackend::new(config(pg, &settings))
        .await
        .expect("create TLS PostgresBackend");
    backend.init_schema().await.expect("init TLS test schema");
    let tenant = TenantContext::new(
        TenantId::new(format!("tls-cancel-{}", uuid::Uuid::new_v4().simple())),
        TenantPermissions::full_access(),
    );
    backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "p-tls-cancel"}),
            FhirVersion::default_enabled(),
        )
        .await
        .expect("seed patient");

    // Open an independent TLS observer connection to inspect pg_stat_activity & pg_stat_ssl.
    let mut obs_cfg = tokio_postgres::Config::new();
    obs_cfg
        .host(&pg.host)
        .port(pg.port)
        .dbname("postgres")
        .user("postgres")
        .password("postgres")
        .ssl_mode(tokio_postgres::config::SslMode::Require)
        .channel_binding(tokio_postgres::config::ChannelBinding::Require);
    let (observer, obs_conn) = obs_cfg
        .connect(settings.connector().expect("tls connector"))
        .await
        .expect("connect TLS observer");
    let obs_task = tokio::spawn(async move {
        let _ = obs_conn.await;
    });

    let runner = backend.sof_runner().expect("postgres sof_runner");
    let view = json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Patient",
        "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
    });
    let make_query = |sql: String| NativeSqlQuery {
        relations: vec![NativeRelation {
            name: "__sof_node_0".to_string(),
            display: "pts".to_string(),
            labels: vec!["pts".to_string()],
            source: NativeRelationSource::View(view.clone()),
            slice: None,
        }],
        sql,
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 100,
        timeout: std::time::Duration::from_secs(60),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };

    let marker = format!("tls_cancel_{}", uuid::Uuid::new_v4().simple());
    let slow_query = make_query(format!(
        "WITH RECURSIVE c(n) AS ( \
           SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 40000000 \
         ) SELECT COUNT(*) AS {marker} FROM c JOIN pts ON 1 = 1"
    ));
    let pattern = format!("%{marker}%");
    let mut slow_fut = Box::pin(runner.run_sql_query(&tenant, slow_query));
    let (abandoned_pid, on_ssl) = tokio::select! {
        res = &mut slow_fut => panic!("slow TLS query finished before drop: {:?}", res.map(|r| r.rows.len())),
        observed = async {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(row) = observer
                    .query_opt(
                        "SELECT a.pid, COALESCE(s.ssl, false) \
                         FROM pg_stat_activity a \
                         LEFT JOIN pg_stat_ssl s ON s.pid = a.pid \
                         WHERE a.pid <> pg_backend_pid() \
                           AND a.state = 'active' \
                           AND a.query LIKE $1 \
                         LIMIT 1",
                        &[&pattern],
                    )
                    .await
                    .expect("query pg_stat_activity")
                {
                    let pid: i32 = row.get(0);
                    let ssl: bool = row.get(1);
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    return (pid, ssl);
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for active TLS query matching {pattern}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        } => observed,
    };
    assert!(
        on_ssl,
        "abandoned SOF query backend pid {abandoned_pid} must be connected over TLS"
    );
    drop(slow_fut);

    // Both slots of the 2-connection TLS pool must serve follow-up queries promptly.
    let probe_start = std::time::Instant::now();
    let (r1, r2) = tokio::join!(
        runner.run_sql_query(&tenant, make_query("SELECT COUNT(*) AS a FROM pts".into())),
        runner.run_sql_query(&tenant, make_query("SELECT COUNT(*) AS b FROM pts".into())),
    );
    r1.expect("TLS probe 1");
    r2.expect("TLS probe 2");
    assert!(
        probe_start.elapsed() < std::time::Duration::from_secs(3),
        "2-conn TLS pool stalled after disconnect: {:?}",
        probe_start.elapsed()
    );

    // Abandoned backend must leave active state quickly (cancelled over TLS).
    let cancel_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let active: bool = observer
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND state = 'active')",
                &[&abandoned_pid],
            )
            .await
            .expect("check pid inactive")
            .get(0);
        if !active {
            break;
        }
        assert!(
            std::time::Instant::now() < cancel_deadline,
            "abandoned TLS backend pid {abandoned_pid} stayed active past 3 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    obs_task.abort();
}
