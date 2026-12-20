use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::api::{parse_cors_origins, ServerConfig};
use crate::audit::AuditSink;
use crate::auth::{OidcConfig, Role};
use crate::deid::{DeidConfig, DeidPolicyFile, DeidProfile};
use crate::dimse::{
    build_dimse_tls_acceptor, build_dimse_tls_connector, parse_move_destinations,
    serve_dimse_scp_with_audit_and_shutdown, validate_ae_title, DimseConfig,
    DimseOutboundTlsConfig, DimseTlsClientConfig, DimseTlsConfig,
};
#[cfg(feature = "onnx")]
use crate::embedding::Embedder;
use crate::embedding::HttpEmbedder;
use crate::metrics::AppMetrics;
#[cfg(feature = "onnx")]
use crate::onnx_embed::{parse_image_norm_preset, OnnxEmbedder, OnnxEmbedderConfig};
use crate::prefetch::{PrefetchConfig, PrefetchPolicy};
use crate::spool::{IngestMode, SpoolConfig, StudySpooler};
use crate::sql::{execute_lance_sql, format_batches, QueryFormat, QueryOptions};
use crate::store::{
    build_storage_options_from_env, translate_storage_uri, DicomLanceStore,
};
use crate::stow_client::parse_stow_destination_uri;
use crate::webhooks::{
    validate_webhook_events, validate_webhook_url, WebhookDispatcher, WebhookTargetConfig,
    DEFAULT_WEBHOOK_MAX_RETRIES, DEFAULT_WEBHOOK_TIMEOUT_MS,
};
use tracing_subscriber::EnvFilter;

fn parse_bool_env(name: &str) -> Option<bool> {
    std::env::var(name).ok().map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn parse_token_list_env(name: &str) -> Vec<String> {
    std::env::var(name)
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn default_dataset_uri() -> String {
    std::env::var("DATASET_URI")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("DATA_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "./data".to_string())
}

fn print_query_usage() {
    println!(
        "Tomo (dicom-lance) v{} — Embedded Apache DataFusion SQL CLI\n\n\
         USAGE:\n  tomo query [OPTIONS] <SQL>\n\n\
         TABLES:\n  \
           dicom_series               Study/series metadata, SR text, cohort_tags, 768-d series_embedding\n  \
           dicom_frames               Slice geometry, dicom_json_header, Blob V2 pixel_frame_blob\n\n\
         OPTIONS:\n  \
           --dataset-uri <URI>        Local path or s3:// / gs:// / az:// Lance URI (default: ./data)\n  \
           --data-dir <PATH>          Alias for --dataset-uri\n  \
           --format <FMT>             Output format: table | json | ndjson | csv (default: table)\n  \
           --file <PATH>              Read SQL query from file instead of positional <SQL>\n  \
           --series-version <VER>     Optional Lance time-travel snapshot version for dicom_series\n  \
           --frames-version <VER>     Optional Lance time-travel snapshot version for dicom_frames\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

async fn run_query_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut opts = QueryOptions {
        dataset_uri: default_dataset_uri(),
        ..QueryOptions::default()
    };
    let mut sql_arg: Option<String> = None;
    let mut sql_file: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_query_usage();
                return Ok(());
            }
            "--data-dir" | "--dataset-uri" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("missing value after --data-dir / --dataset-uri")?;
                opts.dataset_uri = v.clone();
            }
            "--format" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --format")?;
                opts.format = QueryFormat::parse(v)?;
            }
            "--file" | "-f" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --file")?;
                sql_file = Some(PathBuf::from(v));
            }
            "--series-version" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --series-version")?;
                opts.series_version = Some(v.parse()?);
            }
            "--frames-version" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --frames-version")?;
                opts.frames_version = Some(v.parse()?);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown query option: {other}").into());
            }
            positional => {
                if sql_arg.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                sql_arg = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let sql = if let Some(path) = sql_file {
        std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read SQL file {}: {e}", path.display()))?
    } else if let Some(inline) = sql_arg {
        inline
    } else {
        print_query_usage();
        return Err("missing SQL query (pass <SQL> or --file <PATH>)".into());
    };

    let batches = execute_lance_sql(&sql, &opts).await?;
    let rendered = format_batches(&batches, opts.format)?;
    print!("{rendered}");
    Ok(())
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("query") {
        return run_query_subcommand(&raw_args[1..]).await;
    }

    for flag in &raw_args {
        match flag.as_str() {
            "-V" | "--version" => {
                println!("tomo (dicom-lance) {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-h" | "--help" => {
                println!(
                    "Tomo (dicom-lance) v{} — Open Medical Imaging Lakehouse\n\n\
                     USAGE:\n  tomo [OPTIONS]          (or dicom-lance [OPTIONS])\n  tomo query [OPTIONS] <SQL>\n\n\
                     OPTIONS:\n  \
                       --host <ADDR>              HTTP bind address (default: 127.0.0.1)\n  \
                       --port <PORT>              HTTP/DICOMweb port (default: 8090)\n  \
                       --dataset-uri <URI>        Local path or s3:// / gs:// / az:// Lance URI (default: ./data)\n  \
                       --data-dir <PATH>          Alias for --dataset-uri\n  \
                       --warehouse-uri <URI>      Lance warehouse root URI (supports storage:// translation)\n  \
                       --tenant-slug <SLUG>       Tenant slug for per-tenant warehouse layout (tenant_<slug>)\n  \
                       --register-lance-namespace Opt-in DirectoryNamespace __manifest table registration\n  \
                       --seed-on-start            Seed built-in CT/SR/SEG + MR phantoms on boot\n  \
                       --dimse-port <PORT>        Enable DIMSE SCP TCP listener (e.g. 11112)\n  \
                       --dimse-ae-title <AE>      Local DIMSE AE Title (default: DICOMLANCE)\n  \
                       --dimse-allowed-calling-ae <AE[,AE]> Allowlisted Calling AE Titles (repeatable)\n  \
                       --ingest-mode <MODE>       DIMSE ingest mode: lance, header_only, staging, or both\n  \
                       --spool-dir <PATH>         WAL study spool & staging directory\n  \
                       --spool-grace-ms <N>       Post-release study debounce settle ms (default: 500)\n  \
                       --spool-idle-ms <N>        In-study idle debounce ms (default: 5000)\n  \
                       --spool-max-wait-ms <N>    Max study assembly wait cap ms (default: 60000)\n  \
                       --spool-max-inflight-bytes <B> Max inflight cached bytes before backpressure (default: 536870912)\n  \
                       --spool-max-history-entries <N> Max retained assembled study history entries (default: 10000)\n  \
                       --dimse-move-dest <AE=H:P> Register C-MOVE / HTTP PACS destination (host:port or tls://host:port[?sni=host])\n  \
                       --stow-dest <AE=URL>       Register outbound DICOMweb STOW-RS destination (stow://, stows://, http://, https://)\n  \
                       --dimse-tls-cert <PATH>    PEM certificate chain for DIMSE TLS SCP\n  \
                       --dimse-tls-key <PATH>     PEM private key for DIMSE TLS SCP\n  \
                       --dimse-tls-client-ca <P>  Optional PEM client CA for DIMSE mTLS\n  \
                       --dimse-tls-outbound-ca <P> PEM CA bundle for outbound tls:// DIMSE SCU\n  \
                       --dimse-tls-outbound-cert <P> Optional PEM client cert for outbound mTLS\n  \
                       --dimse-tls-outbound-key <P> Optional PEM client key for outbound mTLS\n  \
                       --api-token <TOKEN>        Legacy Admin Bearer token (or use --api-token-read/-annotate/-admin)\n  \
                       --oidc-issuer <URL>        OIDC issuer URL for JWKS JWT Bearer verification\n  \
                       --oidc-audience <AUD>      Expected JWT `aud` claim (optional)\n  \
                       --oidc-jwks-url <URL>      Override OIDC JWKS URL (defaults to .well-known discovery)\n  \
                       --oidc-role-claim <CLAIM>  JWT claim path mapping to read/annotate/admin (default: roles)\n  \
                       --oidc-default-role <ROLE> Fallback RBAC role when token lacks role claim (optional)\n  \
                       --oidc-jwks-ttl-secs <N>   JWKS cache TTL in seconds (default: 300)\n  \
                       --oidc-tenant-claim <NAME> JWT claim path carrying tenant slug/ID (optional)\n  \
                       --expected-tenant <SLUG>   Fail closed (403) unless JWT tenant claim matches\n  \
                       --disable-static-tokens    Refuse startup if any static API_TOKEN* is configured\n  \
                       --audit-log <PATH>         Enable SHA-256 hash-chained NDJSON audit sink\n  \
                       --audit-stdout-json        Emit zero-PHI structured JSON audit records to stdout\n  \
                       --otlp-endpoint <URL>      OTLP gRPC exporter endpoint (requires --features otlp)\n  \
                       --webhook-url <URL>        Register signed event webhook endpoint (repeatable)\n  \
                       --webhook-secret <SECRET>  Shared HMAC-SHA256 signing secret for CLI webhooks\n  \
                       --webhook-events <LIST>    Comma-separated webhook events (default: all study/SR/retention)\n  \
                       --ups-auto-enqueue         Auto-create SCHEDULED UPS-RS worklist tasks on imaging ingest\n  \
                       --ups-auto-label <LABEL>   Worklist label for auto-enqueued tasks (default: AI_TRIAGE)\n  \
                       --worklist-path <PATH>     Persist UPS-RS worklist items as JSON at <PATH>\n  \
                       --deidentify               Enable PS3.15 de-identification on ingest\n  \
                       --deidentify-salt <SALT>   HMAC/UID salt for deterministic de-identification\n  \
                       --deid-profile <PROFILE>   PS3.15 profile (basic, retain_longitudinal_dates, retain_safe_private, research_custom)\n  \
                       --deid-policy <PATH>       Optional JSON policy file defining custom keep/remove tags & private creators\n  \
                       --prefetch-auto            Auto-prefetch prior studies via C-FIND/C-MOVE on imaging ingest\n  \
                       --prefetch-source-ae <AE>  Peer AE registered in --dimse-move-dest to query/pull priors from\n  \
                       --prefetch-move-dest-ae <AE> Local C-MOVE destination AE (default: --dimse-ae-title)\n  \
                       --prefetch-max-priors <N>  Maximum prior studies to pull per current study (default: 3)\n  \
                       --prefetch-lookback-days <D> Prior study lookback window in days (default: 365)\n  \
                       --prefetch-no-match-modality   Allow priors of any modality\n  \
                       --prefetch-no-match-body-part  Allow priors of any body part\n  \
                       -V, --version              Print version and exit\n  \\
                       -h, --help                 Print help and exit",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            _ => {}
        }
    }

    let _ = ();

    let mut host: IpAddr = std::env::var("HOST")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
    let mut port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8090);
    let mut dataset_uri = std::env::var("DATASET_URI")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("DATA_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "./data".to_string());
    let mut warehouse_uri = std::env::var("LANCE_WAREHOUSE_URI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut tenant_slug = std::env::var("TENANT_SLUG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut register_lance_namespace =
        parse_bool_env("REGISTER_LANCE_NAMESPACE").unwrap_or(false);
    let mut static_dir = std::env::var("STATIC_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./web/dist"));
    let mut seed_on_start = parse_bool_env("SEED_ON_START").unwrap_or(false);
    let mut embedder_url = std::env::var("EMBEDDER_URL")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut embedder_api_key = std::env::var("EMBEDDER_API_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut embedder_model = std::env::var("EMBEDDER_MODEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "text-embedding-3-small".to_string());

    let mut api_token = std::env::var("API_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut read_tokens = parse_token_list_env("API_TOKEN_READ");
    let mut annotate_tokens = parse_token_list_env("API_TOKEN_ANNOTATE");
    let mut admin_tokens = parse_token_list_env("API_TOKEN_ADMIN");
    let mut oidc_issuer = std::env::var("OIDC_ISSUER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut oidc_audience = std::env::var("OIDC_AUDIENCE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut oidc_jwks_url = std::env::var("OIDC_JWKS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut oidc_role_claim = std::env::var("OIDC_ROLE_CLAIM")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "roles".to_string());
    let mut oidc_default_role: Option<Role> = std::env::var("OIDC_DEFAULT_ROLE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| Role::parse(&s))
        .transpose()?;
    let mut oidc_jwks_ttl_secs: u64 = std::env::var("OIDC_JWKS_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let mut oidc_tenant_claim = std::env::var("OIDC_TENANT_CLAIM")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut expected_tenant = std::env::var("EXPECTED_TENANT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut disable_static_tokens = parse_bool_env("DISABLE_STATIC_TOKENS").unwrap_or(false);
    let mut audit_log_path = std::env::var("AUDIT_LOG_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut audit_stdout_json = parse_bool_env("AUDIT_STDOUT_JSON").unwrap_or(false);
    let mut otlp_endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut webhook_urls: Vec<String> = std::env::var("WEBHOOK_URL")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut webhook_secret: Option<String> = std::env::var("WEBHOOK_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut webhook_events: Vec<String> = std::env::var("WEBHOOK_EVENTS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut ups_auto_enqueue = parse_bool_env("UPS_AUTO_ENQUEUE").unwrap_or(false);
    let mut ups_auto_label = std::env::var("UPS_AUTO_LABEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "AI_TRIAGE".to_string());
    let mut ups_worklist_path = std::env::var("WORKLIST_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut inference_url = std::env::var("INFERENCE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut inference_token = std::env::var("INFERENCE_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut cors_origins: Vec<String> = std::env::var("CORS_ORIGINS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut deid_enabled = parse_bool_env("DEIDENTIFY").unwrap_or(false);
    let mut deid_salt = std::env::var("DEIDENTIFY_SALT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut deid_profile_raw = std::env::var("DEID_PROFILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut deid_policy_path = std::env::var("DEID_POLICY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut allow_dir_ingest_override = parse_bool_env("ALLOW_DIRECTORY_INGEST");
    let mut dimse_host: Option<IpAddr> = std::env::var("DIMSE_HOST")
        .ok()
        .and_then(|v| v.parse().ok());
    let mut dimse_port: Option<u16> = std::env::var("DIMSE_PORT")
        .ok()
        .and_then(|v| v.parse().ok());
    let mut dimse_ae_title = std::env::var("DIMSE_AE_TITLE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "DICOMLANCE".to_string());
    let mut dimse_strict_ae = parse_bool_env("DIMSE_STRICT_AE").unwrap_or(false);
    let mut dimse_allowed_calling_raw: Vec<String> = std::env::var("DIMSE_ALLOWED_CALLING_AES")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut ingest_mode = match std::env::var("INGEST_MODE") {
        Ok(raw) if !raw.trim().is_empty() => {
            IngestMode::parse(&raw).map_err(std::io::Error::other)?
        }
        _ => IngestMode::Lance,
    };
    let mut spool_dir = std::env::var("SPOOL_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut spool_grace_ms: u64 = std::env::var("SPOOL_GRACE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let mut spool_idle_ms: u64 = std::env::var("SPOOL_IDLE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5_000);
    let mut spool_max_wait_ms: u64 = std::env::var("SPOOL_MAX_WAIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000);
    let mut spool_max_inflight_bytes: usize = std::env::var("SPOOL_MAX_INFLIGHT_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512 * 1024 * 1024);
    let mut spool_max_history_entries: usize = std::env::var("SPOOL_MAX_HISTORY_ENTRIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000);
    let mut dimse_move_dests = match std::env::var("DIMSE_MOVE_DESTINATIONS") {
        Ok(raw) => parse_move_destinations(&raw)?,
        Err(_) => std::collections::BTreeMap::new(),
    };
    if let Ok(raw) = std::env::var("STOW_DESTINATIONS") {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some((ae_raw, url_raw)) = part.split_once('=') else {
                return Err(Box::new(std::io::Error::other(format!(
                    "invalid STOW_DESTINATIONS entry {part:?}: expected AE=URL"
                ))));
            };
            let ae = validate_ae_title(ae_raw)?;
            let target = parse_stow_destination_uri(url_raw).map_err(std::io::Error::other)?;
            dimse_move_dests.insert(ae, target.original);
        }
    }
    let mut prefetch_auto = parse_bool_env("PREFETCH_AUTO").unwrap_or(false);
    let mut prefetch_source_ae = std::env::var("PREFETCH_SOURCE_AE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut prefetch_move_dest_ae = std::env::var("PREFETCH_MOVE_DEST_AE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut prefetch_max_priors: usize = std::env::var("PREFETCH_MAX_PRIORS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let mut prefetch_lookback_days: u32 = std::env::var("PREFETCH_LOOKBACK_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(365);
    let mut prefetch_match_modality = parse_bool_env("PREFETCH_MATCH_MODALITY").unwrap_or(true);
    let mut prefetch_match_body_part = parse_bool_env("PREFETCH_MATCH_BODY_PART").unwrap_or(true);
    let mut dimse_tls_cert = std::env::var("DIMSE_TLS_CERT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_key = std::env::var("DIMSE_TLS_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_client_ca = std::env::var("DIMSE_TLS_CLIENT_CA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_outbound_ca = std::env::var("DIMSE_TLS_OUTBOUND_CA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_outbound_cert = std::env::var("DIMSE_TLS_OUTBOUND_CERT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_outbound_key = std::env::var("DIMSE_TLS_OUTBOUND_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let mut onnx_vision_model = std::env::var("ONNX_VISION_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut onnx_text_model = std::env::var("ONNX_TEXT_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut onnx_tokenizer = std::env::var("ONNX_TOKENIZER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut onnx_dylib = std::env::var("ORT_DYLIB_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut onnx_image_size: usize = std::env::var("ONNX_IMAGE_SIZE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(224);
    let mut onnx_norm = std::env::var("ONNX_NORM")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "clip".to_string());
    let mut onnx_max_tokens: usize = std::env::var("ONNX_MAX_TOKENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(77);
    let mut onnx_threads: usize = std::env::var("ONNX_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => {
                if let Some(v) = args.next() {
                    host = v.parse()?;
                }
            }
            "--port" => {
                if let Some(v) = args.next() {
                    port = v.parse()?;
                }
            }
            "--data-dir" | "--dataset-uri" => {
                if let Some(v) = args.next() {
                    dataset_uri = v;
                }
            }
            "--static-dir" => {
                if let Some(v) = args.next() {
                    static_dir = PathBuf::from(v);
                }
            }
            "--seed-on-start" => {
                seed_on_start = true;
            }
            "--embedder-url" => {
                if let Some(v) = args.next() {
                    embedder_url = Some(v);
                }
            }
            "--embedder-api-key" => {
                if let Some(v) = args.next() {
                    embedder_api_key = Some(v);
                }
            }
            "--embedder-model" => {
                if let Some(v) = args.next() {
                    embedder_model = v;
                }
            }
            "--api-token" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    api_token = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--api-token-read" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        read_tokens.push(trimmed);
                    }
                }
            }
            "--api-token-annotate" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        annotate_tokens.push(trimmed);
                    }
                }
            }
            "--api-token-admin" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        admin_tokens.push(trimmed);
                    }
                }
            }
            "--oidc-issuer" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_issuer = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--oidc-audience" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_audience = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--oidc-jwks-url" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_jwks_url = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--oidc-role-claim" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        oidc_role_claim = trimmed;
                    }
                }
            }
            "--oidc-default-role" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_default_role = if trimmed.is_empty() {
                        None
                    } else {
                        Some(Role::parse(&trimmed)?)
                    };
                }
            }
            "--oidc-jwks-ttl-secs" => {
                if let Some(v) = args.next() {
                    oidc_jwks_ttl_secs = v.parse()?;
                }
            }
            "--oidc-tenant-claim" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_tenant_claim = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--expected-tenant" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    expected_tenant = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--disable-static-tokens" => {
                disable_static_tokens = true;
            }
            "--audit-log" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    audit_log_path = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
                }
            }
            "--audit-stdout-json" => {
                audit_stdout_json = true;
            }
            "--otlp-endpoint" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    otlp_endpoint = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--webhook-url" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        webhook_urls.push(trimmed);
                    }
                }
            }
            "--webhook-secret" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    webhook_secret = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--webhook-events" => {
                if let Some(v) = args.next() {
                    webhook_events = v
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            }
            "--warehouse-uri" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        warehouse_uri = Some(trimmed.to_string());
                    }
                }
            }
            "--tenant-slug" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        tenant_slug = Some(trimmed.to_string());
                    }
                }
            }
            "--register-lance-namespace" => {
                register_lance_namespace = true;
            }
            "--ups-auto-enqueue" => {
                ups_auto_enqueue = true;
            }
            "--ups-auto-label" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        ups_auto_label = trimmed;
                    }
                }
            }
            "--worklist-path" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    ups_worklist_path = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
                }
            }
            "--inference-url" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    inference_url = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--inference-token" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    inference_token = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--cors-origin" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        cors_origins.push(trimmed);
                    }
                }
            }
            "--deidentify" => {
                deid_enabled = true;
            }
            "--deidentify-salt" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        deid_salt = Some(v);
                    }
                }
            }
            "--deid-profile" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        deid_profile_raw = Some(v);
                    }
                }
            }
            "--deid-policy" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        deid_policy_path = Some(PathBuf::from(v));
                    }
                }
            }
            "--allow-directory-ingest" => {
                allow_dir_ingest_override = Some(true);
            }
            "--disable-directory-ingest" => {
                allow_dir_ingest_override = Some(false);
            }
            "--dimse-port" => {
                if let Some(v) = args.next() {
                    dimse_port = Some(v.parse()?);
                }
            }
            "--dimse-host" => {
                if let Some(v) = args.next() {
                    dimse_host = Some(v.parse()?);
                }
            }
            "--dimse-ae-title" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        dimse_ae_title = trimmed;
                    }
                }
            }
            "--dimse-strict-ae" => {
                dimse_strict_ae = true;
            }
            "--dimse-allowed-calling-ae" => {
                if let Some(v) = args.next() {
                    for part in v.split(',') {
                        let trimmed = part.trim();
                        if !trimmed.is_empty() {
                            dimse_allowed_calling_raw.push(trimmed.to_string());
                        }
                    }
                }
            }
            "--ingest-mode" => {
                if let Some(v) = args.next() {
                    ingest_mode = IngestMode::parse(&v).map_err(std::io::Error::other)?;
                }
            }
            "--spool-dir" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        spool_dir = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--spool-grace-ms" => {
                if let Some(v) = args.next() {
                    spool_grace_ms = v.parse()?;
                }
            }
            "--spool-idle-ms" => {
                if let Some(v) = args.next() {
                    spool_idle_ms = v.parse()?;
                }
            }
            "--spool-max-wait-ms" => {
                if let Some(v) = args.next() {
                    spool_max_wait_ms = v.parse()?;
                }
            }
            "--spool-max-inflight-bytes" => {
                if let Some(v) = args.next() {
                    spool_max_inflight_bytes = v.parse()?;
                }
            }
            "--spool-max-history-entries" => {
                if let Some(v) = args.next() {
                    spool_max_history_entries = v.parse()?;
                }
            }
            "--dimse-move-dest" => {
                if let Some(v) = args.next() {
                    for (ae, dst) in parse_move_destinations(&v)? {
                        dimse_move_dests.insert(ae, dst);
                    }
                }
            }
            "--stow-dest" => {
                if let Some(v) = args.next() {
                    for part in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        let Some((ae_raw, url_raw)) = part.split_once('=') else {
                            return Err(Box::new(std::io::Error::other(format!(
                                "invalid --stow-dest entry {part:?}: expected AE=URL"
                            ))));
                        };
                        let ae = validate_ae_title(ae_raw)?;
                        let target =
                            parse_stow_destination_uri(url_raw).map_err(std::io::Error::other)?;
                        dimse_move_dests.insert(ae, target.original);
                    }
                }
            }
            "--prefetch-auto" => {
                prefetch_auto = true;
            }
            "--prefetch-source-ae" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    prefetch_source_ae = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--prefetch-move-dest-ae" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    prefetch_move_dest_ae = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--prefetch-max-priors" => {
                if let Some(v) = args.next() {
                    prefetch_max_priors = v.parse()?;
                }
            }
            "--prefetch-lookback-days" => {
                if let Some(v) = args.next() {
                    prefetch_lookback_days = v.parse()?;
                }
            }
            "--prefetch-no-match-modality" => {
                prefetch_match_modality = false;
            }
            "--prefetch-no-match-body-part" => {
                prefetch_match_body_part = false;
            }
            "--dimse-tls-cert" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_cert = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-key" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_key = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-client-ca" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_client_ca = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-outbound-ca" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_outbound_ca = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-outbound-cert" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_outbound_cert = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-outbound-key" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_outbound_key = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--onnx-vision-model" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_vision_model = Some(PathBuf::from(v));
                    }
                }
            }
            "--onnx-text-model" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_text_model = Some(PathBuf::from(v));
                    }
                }
            }
            "--onnx-tokenizer" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_tokenizer = Some(PathBuf::from(v));
                    }
                }
            }
            "--onnx-dylib" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_dylib = Some(PathBuf::from(v));
                    }
                }
            }
            "--onnx-image-size" => {
                if let Some(v) = args.next() {
                    onnx_image_size = v.parse()?;
                }
            }
            "--onnx-norm" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_norm = v;
                    }
                }
            }
            "--onnx-max-tokens" => {
                if let Some(v) = args.next() {
                    onnx_max_tokens = v.parse()?;
                }
            }
            "--onnx-threads" => {
                if let Some(v) = args.next() {
                    onnx_threads = v.parse()?;
                }
            }
            _ => {}
        }
    }

    parse_cors_origins(&cors_origins)?;
    let allow_directory_ingest = allow_dir_ingest_override.unwrap_or_else(|| host.is_loopback());

    let default_deid = DeidConfig::default();
    let mut deid = DeidConfig {
        enabled: deid_enabled,
        salt: deid_salt.unwrap_or(default_deid.salt),
        ..default_deid
    };
    if let Some(profile_str) = deid_profile_raw {
        deid = deid.with_profile(DeidProfile::parse(&profile_str)?);
    }
    if let Some(policy_path) = deid_policy_path {
        let policy = DeidPolicyFile::load_from_path(&policy_path)?;
        policy.apply_to_config(&mut deid)?;
    }

    let _otel_guard = init_tracing(otlp_endpoint.as_deref()).map_err(std::io::Error::other)?;

    if !static_dir.exists() {
        let crate_dist = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/dist");
        if crate_dist.exists() {
            static_dir = crate_dist;
        }
    }

    let (storage_scheme, storage_options) = build_storage_options_from_env();
    let mut store = if let Some(ref wh_uri) = warehouse_uri {
        DicomLanceStore::from_warehouse_uri(
            wh_uri,
            &storage_scheme,
            tenant_slug.as_deref(),
            storage_options,
            register_lance_namespace,
        )?
    } else {
        let resolved_dataset_uri = translate_storage_uri(&dataset_uri, &storage_scheme);
        let mut st = DicomLanceStore::from_uri(&resolved_dataset_uri)?
            .with_storage_options(storage_options);
        if register_lance_namespace {
            let root = format!("{}/lance", st.root_uri().trim_end_matches('/'));
            st = st.with_lance_namespace_registration(root, None);
        }
        st
    };
    if let Some(vision_path) = onnx_vision_model {
        #[cfg(feature = "onnx")]
        {
            let norm = parse_image_norm_preset(&onnx_norm)?;
            let cfg = OnnxEmbedderConfig {
                vision_model_path: vision_path.clone(),
                text_model_path: onnx_text_model.clone(),
                tokenizer_path: onnx_tokenizer.clone(),
                dylib_path: onnx_dylib.clone(),
                image_size: onnx_image_size,
                norm,
                max_tokens: onnx_max_tokens,
                intra_threads: onnx_threads,
            };
            let onnx_embedder = OnnxEmbedder::from_config(cfg)?;
            tracing::info!(
                embedder = onnx_embedder.name(),
                vision_model = %vision_path.display(),
                multimodal = onnx_embedder.is_multimodal(),
                image_size = onnx_image_size,
                norm = norm.as_str(),
                "configured CPU ONNX Runtime embedder"
            );
            store = store.with_embedder(Arc::new(onnx_embedder));
        }
        #[cfg(not(feature = "onnx"))]
        {
            let _ = (
                vision_path,
                onnx_text_model,
                onnx_tokenizer,
                onnx_dylib,
                onnx_image_size,
                onnx_norm,
                onnx_max_tokens,
                onnx_threads,
            );
            return Err(
                "ONNX embedder requested (--onnx-vision-model / ONNX_VISION_MODEL), \
                        but this binary was compiled without --features onnx"
                    .into(),
            );
        }
    } else if let Some(url) = embedder_url.filter(|u| !u.trim().is_empty()) {
        tracing::info!(embedder_url = %url, model = %embedder_model, "configured external OpenAI-compatible embedder");
        store = store.with_embedder(Arc::new(HttpEmbedder::new(
            url,
            embedder_api_key,
            embedder_model,
        )));
    } else {
        let _ = (
            onnx_text_model,
            onnx_tokenizer,
            onnx_dylib,
            onnx_image_size,
            onnx_norm,
            onnx_max_tokens,
            onnx_threads,
        );
    }

    let validated_ae = if dimse_port.is_some() {
        Some(validate_ae_title(&dimse_ae_title)?)
    } else {
        None
    };

    let dimse_tls = match (dimse_tls_cert, dimse_tls_key, dimse_tls_client_ca) {
        (Some(cert_path), Some(key_path), client_ca_path) => {
            let cfg = DimseTlsConfig {
                cert_path,
                key_path,
                client_ca_path,
            };
            let _ = build_dimse_tls_acceptor(&cfg)?;
            Some(cfg)
        }
        (None, None, None) => None,
        (None, None, Some(_)) => {
            return Err(
                "--dimse-tls-client-ca requires --dimse-tls-cert and --dimse-tls-key".into(),
            );
        }
        _ => {
            return Err("--dimse-tls-cert and --dimse-tls-key must be specified together".into());
        }
    };

    let dimse_outbound_tls = match (
        dimse_tls_outbound_ca,
        dimse_tls_outbound_cert,
        dimse_tls_outbound_key,
    ) {
        (Some(ca_cert_path), client_cert_path, client_key_path) => {
            let probe = DimseTlsClientConfig {
                server_name: "localhost".to_string(),
                ca_cert_path: ca_cert_path.clone(),
                client_cert_path: client_cert_path.clone(),
                client_key_path: client_key_path.clone(),
            };
            let _ = build_dimse_tls_connector(&probe)?;
            Some(DimseOutboundTlsConfig {
                ca_cert_path,
                client_cert_path,
                client_key_path,
            })
        }
        (None, None, None) => None,
        (None, Some(_), _) | (None, _, Some(_)) => {
            return Err(
                "--dimse-tls-outbound-cert/--dimse-tls-outbound-key require --dimse-tls-outbound-ca"
                    .into(),
            );
        }
    };

    let has_static_tokens = api_token.is_some()
        || !read_tokens.is_empty()
        || !annotate_tokens.is_empty()
        || !admin_tokens.is_empty();
    validate_startup_security_policy(
        host,
        disable_static_tokens,
        has_static_tokens,
        deid.enabled,
        deid.uses_default_salt(),
    )
    .map_err(std::io::Error::other)?;

    if prefetch_auto {
        let Some(ref src_ae) = prefetch_source_ae else {
            return Err("--prefetch-auto requires --prefetch-source-ae (PREFETCH_SOURCE_AE)".into());
        };
        if !dimse_move_dests.contains_key(src_ae) {
            return Err(format!(
                "--prefetch-source-ae {src_ae:?} must be registered in --dimse-move-dest (DIMSE_MOVE_DESTINATIONS)"
            )
            .into());
        }
    }

    let oidc = oidc_issuer.map(|issuer| OidcConfig {
        issuer,
        audience: oidc_audience,
        jwks_url: oidc_jwks_url,
        role_claim: oidc_role_claim,
        default_role: oidc_default_role,
        jwks_cache_ttl_secs: oidc_jwks_ttl_secs,
        tenant_claim: oidc_tenant_claim,
        expected_tenant,
    });

    let normalized_webhook_events = if webhook_urls.is_empty() {
        Vec::new()
    } else {
        validate_webhook_events(&webhook_events)?
    };
    let mut webhooks_cfg = Vec::with_capacity(webhook_urls.len());
    for (idx, raw_url) in webhook_urls.iter().enumerate() {
        let valid_url = validate_webhook_url(raw_url)?;
        webhooks_cfg.push(WebhookTargetConfig {
            id: format!("wh-boot-{:02}", idx + 1),
            url: valid_url,
            secret: webhook_secret.clone(),
            events: normalized_webhook_events.clone(),
            max_retries: DEFAULT_WEBHOOK_MAX_RETRIES,
            timeout_ms: DEFAULT_WEBHOOK_TIMEOUT_MS,
        });
    }

    let allowed_calling_aes: Option<BTreeSet<String>> = if dimse_allowed_calling_raw.is_empty() {
        None
    } else {
        let mut set = BTreeSet::new();
        for raw in &dimse_allowed_calling_raw {
            set.insert(validate_ae_title(raw)?);
        }
        Some(set)
    };

    let peer_registry = Arc::new(
        crate::peers::GatewayPeerRegistry::new(
            dimse_move_dests.clone(),
            store.local_root_dir().map(|p| p.join("gateway_peers.json")),
        )
        .map_err(|e| format!("failed to initialize gateway peer registry: {e}"))?,
    );

    let server_config = ServerConfig {
        api_token,
        read_tokens,
        annotate_tokens,
        admin_tokens,
        oidc,
        cors_origins,
        allow_directory_ingest,
        deid: deid.clone(),
        dimse_ae_title: validated_ae.clone(),
        dimse_port,
        dimse_strict_ae,
        dimse_tls_enabled: dimse_tls.is_some(),
        dimse_mtls_enabled: dimse_tls.as_ref().is_some_and(|t| t.client_ca_path.is_some()),
        dimse_outbound_tls: dimse_outbound_tls.clone(),
        dimse_allowed_calling_aes: allowed_calling_aes
            .as_ref()
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default(),
        dimse_move_destinations: dimse_move_dests.clone(),
        peer_registry: Some(Arc::clone(&peer_registry)),
        ingest_mode,
        audit_log_path,
        webhooks: webhooks_cfg,
        ups_auto_enqueue,
        ups_auto_label,
        ups_worklist_path,
        inference: crate::inference::InferenceConfig {
            remote_url: inference_url,
            remote_token: inference_token,
            timeout_secs: 30,
        },
        prefetch: PrefetchConfig {
            enabled: prefetch_auto,
            source_ae: prefetch_source_ae,
            move_destination_ae: prefetch_move_dest_ae,
            policy: PrefetchPolicy {
                max_priors: prefetch_max_priors,
                lookback_days: prefetch_lookback_days,
                match_modality: prefetch_match_modality,
                match_body_part: prefetch_match_body_part,
            },
        },
    };
    tracing::info!(
        auth_enabled = server_config.auth_enabled(),
        oidc_enabled = server_config.oidc.is_some(),
        rbac_enabled = server_config.rbac_enabled(),
        audit_sink_enabled = server_config.audit_log_path.is_some(),
        webhooks_configured = server_config.webhooks.len(),
        cors_allowlist_count = server_config.cors_origins.len(),
        allow_directory_ingest = server_config.allow_directory_ingest,
        deidentify_enabled = server_config.deid.enabled,
        deid_profile = server_config.deid.profile.as_str(),
        dimse_port = ?server_config.dimse_port,
        dimse_ae_title = ?server_config.dimse_ae_title,
        dimse_tls_enabled = server_config.dimse_tls_enabled,
        dimse_mtls_enabled = dimse_tls.as_ref().is_some_and(|t| t.client_ca_path.is_some()),
        "security and interop configuration initialized"
    );

    let store_arc = Arc::new(store);
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(crate::jobs::JobManager::new());
    let audit = match &server_config.audit_log_path {
        Some(path) => Arc::new(AuditSink::open(path)?.with_stdout_json(audit_stdout_json)),
        None => Arc::new(AuditSink::noop().with_stdout_json(audit_stdout_json)),
    };
    let webhooks = Arc::new(WebhookDispatcher::new(
        server_config.webhooks.clone(),
        Arc::clone(&metrics),
    ));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let sig_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate => {}
        }
        tracing::info!("shutdown signal received; initiating graceful drain");
        let _ = sig_tx.send(true);
    });

    let active_spooler: Option<Arc<StudySpooler>> =
        if dimse_port.is_some() && (spool_dir.is_some() || ingest_mode != IngestMode::Lance) {
            let resolved_spool_dir = spool_dir.clone().unwrap_or_else(|| {
                if dataset_uri.contains("://") {
                    PathBuf::from("./tomo-spool")
                } else {
                    Path::new(&dataset_uri).join("spool")
                }
            });
            Some(StudySpooler::open(
                SpoolConfig {
                    spool_dir: resolved_spool_dir,
                    ingest_mode,
                    grace_ms: spool_grace_ms,
                    idle_debounce_ms: spool_idle_ms,
                    max_study_wait_ms: spool_max_wait_ms,
                    scan_interval_ms: 100,
                    deid: deid.enabled.then(|| deid.clone()),
                    max_history_entries: spool_max_history_entries,
                    max_inflight_bytes: spool_max_inflight_bytes,
                },
                ingest_mode.writes_lance().then(|| Arc::clone(&store_arc)),
                Some(Arc::clone(&webhooks)),
                Some(Arc::clone(&metrics)),
            )?)
        } else {
            None
        };

    let dimse_handle = if let (Some(d_port), Some(ae)) = (dimse_port, validated_ae) {
        let d_addr = SocketAddr::new(dimse_host.unwrap_or(host), d_port);
        let d_listener = tokio::net::TcpListener::bind(d_addr).await?;
        let d_store = Arc::clone(&store_arc);
        let d_metrics = Arc::clone(&metrics);
        let d_shutdown = shutdown_rx.clone();
        let d_cfg = DimseConfig {
            ae_title: ae.clone(),
            strict_ae_title: dimse_strict_ae,
            allowed_calling_aes: allowed_calling_aes.clone(),
            deid,
            move_destinations: dimse_move_dests.clone(),
            tls: dimse_tls.clone(),
            outbound_tls: dimse_outbound_tls.clone(),
            webhooks: Some(Arc::clone(&webhooks)),
            ingest_mode,
            spooler: active_spooler.clone(),
            peer_registry: Some(Arc::clone(&peer_registry)),
            ..DimseConfig::default()
        };
        let d_audit = Arc::clone(&audit);
        tracing::info!(
            addr = %d_addr,
            ae_title = %ae,
            strict_ae = dimse_strict_ae,
            allowed_calling_aes = allowed_calling_aes.as_ref().map_or(0, BTreeSet::len),
            ingest_mode = %ingest_mode,
            spool_enabled = d_cfg.spooler.is_some(),
            tls_enabled = d_cfg.tls.is_some(),
            mtls_enabled = d_cfg.tls.as_ref().is_some_and(|t| t.client_ca_path.is_some()),
            move_destinations = d_cfg.move_destinations.len(),
            "DIMSE C-ECHO/C-STORE/C-FIND/C-GET/C-MOVE SCP listening"
        );
        Some(tokio::spawn(async move {
            if let Err(err) = serve_dimse_scp_with_audit_and_shutdown(
                d_listener, d_store, d_cfg, d_metrics, d_audit, d_shutdown,
            )
            .await
            {
                tracing::error!(%err, "DIMSE SCP stopped with error");
            }
        }))
    } else {
        None
    };

    let addr = SocketAddr::new(host, port);
    let serve_res = crate::api::serve_with_gateway_services(
        addr,
        store_arc,
        Some(static_dir),
        seed_on_start,
        server_config,
        metrics,
        jobs,
        audit,
        webhooks,
        active_spooler.clone(),
        shutdown_rx,
    )
    .await;

    let _ = shutdown_tx.send(true);
    if let Some(handle) = dimse_handle {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(12), handle).await;
    }
    if let Some(spooler) = active_spooler {
        if let Err(err) = spooler.shutdown().await {
            tracing::warn!(%err, "failed to flush spooler during shutdown");
        }
    }
    serve_res
}

/// Enforces production fail-closed startup security invariants:
/// 1. Refuses static bearer tokens when `--disable-static-tokens` / `DISABLE_STATIC_TOKENS=true` is set.
/// 2. Refuses `DEIDENTIFY=true` with the default/empty salt on non-loopback `--host` bindings.
pub fn validate_startup_security_policy(
    host: IpAddr,
    disable_static_tokens: bool,
    has_static_tokens: bool,
    deid_enabled: bool,
    deid_uses_default_salt: bool,
) -> Result<(), String> {
    if disable_static_tokens && has_static_tokens {
        return Err(
            "static API bearer tokens (API_TOKEN / API_TOKEN_*) are configured while --disable-static-tokens is enabled"
                .to_string(),
        );
    }
    if deid_enabled && deid_uses_default_salt && !host.is_loopback() {
        return Err(format!(
            "DEIDENTIFY=true requires an explicit non-default DEIDENTIFY_SALT / --deidentify-salt when listening on non-loopback host {host}"
        ));
    }
    Ok(())
}

#[cfg(feature = "otlp")]
struct OtelTracingGuard {
    provider: opentelemetry_sdk::trace::SdkTracerProvider,
}

#[cfg(feature = "otlp")]
impl Drop for OtelTracingGuard {
    fn drop(&mut self) {
        let _ = self.provider.shutdown();
    }
}

#[cfg(feature = "otlp")]
fn init_tracing(otlp_endpoint: Option<&str>) -> Result<Option<OtelTracingGuard>, String> {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_otlp::WithExportConfig as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if let Some(ep) = otlp_endpoint.map(str::trim).filter(|s| !s.is_empty()) {
        opentelemetry::global::set_text_map_propagator(
            opentelemetry_sdk::propagation::TraceContextPropagator::new(),
        );
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .with_endpoint(ep)
            .build()
            .map_err(|e| format!("failed initializing OTLP exporter: {e}"))?;
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .build();
        let tracer = provider.tracer("dicom-lance");
        opentelemetry::global::set_tracer_provider(provider.clone());
        let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .with(otel_layer)
            .try_init();
        return Ok(Some(OtelTracingGuard { provider }));
    }
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    Ok(None)
}

#[cfg(not(feature = "otlp"))]
struct OtelTracingGuard;

#[cfg(not(feature = "otlp"))]
fn init_tracing(_otlp_endpoint: Option<&str>) -> Result<Option<OtelTracingGuard>, String> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn startup_security_policy_rejects_static_tokens_when_disabled() {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert!(validate_startup_security_policy(lo, true, true, false, true).is_err());
        assert!(validate_startup_security_policy(lo, true, false, false, true).is_ok());
        assert!(validate_startup_security_policy(lo, false, true, false, true).is_ok());
    }

    #[test]
    fn startup_security_policy_rejects_default_deid_salt_on_non_loopback() {
        let any_v4 = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let lo_v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let lo_v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);

        assert!(validate_startup_security_policy(any_v4, false, false, true, true).is_err());
        assert!(validate_startup_security_policy(any_v4, false, false, true, false).is_ok());
        assert!(validate_startup_security_policy(lo_v4, false, false, true, true).is_ok());
        assert!(validate_startup_security_policy(lo_v6, false, false, true, true).is_ok());
    }
}
