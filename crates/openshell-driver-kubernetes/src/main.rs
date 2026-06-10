// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use clap::Parser;
use miette::{IntoDiagnostic, Result, WrapErr};
use std::net::SocketAddr;
use tracing::info;
use tracing_subscriber::EnvFilter;

use openshell_core::VERSION;
use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use openshell_driver_kubernetes::{
    AppArmorProfile, ComputeDriverService, DEFAULT_SANDBOX_SERVICE_ACCOUNT_NAME,
    KubernetesComputeConfig, KubernetesComputeDriver, SupervisorSideloadMethod,
};

#[derive(Parser, Debug)]
#[command(name = "openshell-driver-kubernetes")]
#[command(version = VERSION)]
struct Args {
    #[arg(
        long,
        env = "OPENSHELL_COMPUTE_DRIVER_BIND",
        default_value = "127.0.0.1:50061"
    )]
    bind_address: SocketAddr,

    #[arg(long, env = "OPENSHELL_LOG_LEVEL", default_value = "info")]
    log_level: String,

    #[arg(long, env = "OPENSHELL_SANDBOX_NAMESPACE", default_value = "default")]
    sandbox_namespace: String,

    #[arg(
        long,
        env = "OPENSHELL_K8S_SANDBOX_SERVICE_ACCOUNT",
        default_value = DEFAULT_SANDBOX_SERVICE_ACCOUNT_NAME
    )]
    sandbox_service_account: String,

    #[arg(long, env = "OPENSHELL_SANDBOX_IMAGE")]
    sandbox_image: Option<String>,

    #[arg(long, env = "OPENSHELL_SANDBOX_IMAGE_PULL_POLICY")]
    sandbox_image_pull_policy: Option<String>,

    #[arg(
        long,
        env = "OPENSHELL_SANDBOX_IMAGE_PULL_SECRETS",
        value_delimiter = ','
    )]
    sandbox_image_pull_secrets: Vec<String>,

    #[arg(long, env = "OPENSHELL_GRPC_ENDPOINT")]
    grpc_endpoint: Option<String>,

    #[arg(
        long,
        env = "OPENSHELL_SANDBOX_SSH_SOCKET_PATH",
        default_value = "/run/openshell/ssh.sock"
    )]
    sandbox_ssh_socket_path: String,

    #[arg(long, env = "OPENSHELL_CLIENT_TLS_SECRET_NAME")]
    client_tls_secret_name: Option<String>,

    #[arg(long, env = "OPENSHELL_HOST_GATEWAY_IP")]
    host_gateway_ip: Option<String>,

    #[arg(long, env = "OPENSHELL_SUPERVISOR_IMAGE")]
    supervisor_image: Option<String>,

    #[arg(long, env = "OPENSHELL_SUPERVISOR_IMAGE_PULL_POLICY")]
    supervisor_image_pull_policy: Option<String>,

    #[arg(
        long,
        env = "OPENSHELL_SUPERVISOR_SIDELOAD_METHOD",
        default_value = "image-volume"
    )]
    supervisor_sideload_method: SupervisorSideloadMethod,

    #[arg(long, env = "OPENSHELL_ENABLE_USER_NAMESPACES")]
    enable_user_namespaces: bool,

    #[arg(long, env = "OPENSHELL_K8S_APP_ARMOR_PROFILE")]
    app_armor_profile: Option<AppArmorProfile>,

    /// Default Kubernetes `nodeSelector` for sandbox pods, as a JSON object
    /// string (e.g. `{"pool":"openshell"}`). Merged with any per-request
    /// selectors. Unset/empty omits the field, using the cluster default.
    #[arg(long, env = "OPENSHELL_SANDBOX_NODE_SELECTOR")]
    sandbox_node_selector: Option<String>,

    /// Default Kubernetes `tolerations` for sandbox pods, as a JSON array
    /// string of Toleration objects
    /// (e.g. `[{"key":"x","operator":"Equal","value":"true","effect":"NoSchedule"}]`).
    /// Appended to any per-request tolerations. Unset/empty omits the field.
    #[arg(long, env = "OPENSHELL_SANDBOX_TOLERATIONS")]
    sandbox_tolerations: Option<String>,

    /// Lifetime (seconds) of the projected `ServiceAccount` token
    /// kubelet writes into each sandbox pod for the `IssueSandboxToken`
    /// bootstrap exchange. Kubelet enforces a minimum of 600s; the
    /// gateway clamps values outside `[600, 86400]`. Default 3600.
    #[arg(long, env = "OPENSHELL_K8S_SA_TOKEN_TTL_SECS", default_value_t = 3600)]
    sa_token_ttl_secs: i64,
}

/// Parse a JSON object string into a `BTreeMap<String, String>`.
/// `None`/empty input yields an empty map. Invalid JSON, a non-object
/// top level, or non-string values produce a clear startup error.
fn parse_node_selector(
    raw: Option<&str>,
) -> Result<std::collections::BTreeMap<String, String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(std::collections::BTreeMap::new());
    };
    let value: serde_json::Value = serde_json::from_str(trimmed)
        .into_diagnostic()
        .wrap_err("OPENSHELL_SANDBOX_NODE_SELECTOR is not valid JSON")?;
    let serde_json::Value::Object(map) = value else {
        return Err(miette::miette!(
            "OPENSHELL_SANDBOX_NODE_SELECTOR must be a JSON object of string values"
        ));
    };
    map.into_iter()
        .map(|(k, v)| match v {
            serde_json::Value::String(s) => Ok((k, s)),
            _ => Err(miette::miette!(
                "OPENSHELL_SANDBOX_NODE_SELECTOR value for key '{k}' must be a string"
            )),
        })
        .collect()
}

/// Parse a JSON array string into a `Vec<serde_json::Value>` of Toleration
/// objects. `None`/empty input yields an empty vec. Invalid JSON or a
/// non-array top level produces a clear startup error.
fn parse_tolerations(raw: Option<&str>) -> Result<Vec<serde_json::Value>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    let value: serde_json::Value = serde_json::from_str(trimmed)
        .into_diagnostic()
        .wrap_err("OPENSHELL_SANDBOX_TOLERATIONS is not valid JSON")?;
    match value {
        serde_json::Value::Array(items) => Ok(items),
        _ => Err(miette::miette!(
            "OPENSHELL_SANDBOX_TOLERATIONS must be a JSON array of Toleration objects"
        )),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&args.log_level)),
        )
        .init();

    let driver = KubernetesComputeDriver::new(KubernetesComputeConfig {
        namespace: args.sandbox_namespace,
        service_account_name: args.sandbox_service_account,
        default_image: args.sandbox_image.unwrap_or_default(),
        image_pull_policy: args.sandbox_image_pull_policy.unwrap_or_default(),
        image_pull_secrets: args.sandbox_image_pull_secrets,
        supervisor_image: args
            .supervisor_image
            .unwrap_or_else(|| openshell_core::config::DEFAULT_SUPERVISOR_IMAGE.to_string()),
        supervisor_image_pull_policy: args.supervisor_image_pull_policy.unwrap_or_default(),
        supervisor_sideload_method: args.supervisor_sideload_method,
        grpc_endpoint: args.grpc_endpoint.unwrap_or_default(),
        ssh_socket_path: args.sandbox_ssh_socket_path,
        client_tls_secret_name: args.client_tls_secret_name.unwrap_or_default(),
        host_gateway_ip: args.host_gateway_ip.unwrap_or_default(),
        enable_user_namespaces: args.enable_user_namespaces,
        app_armor_profile: args.app_armor_profile,
        workspace_default_storage_size: std::env::var(
            "OPENSHELL_K8S_WORKSPACE_DEFAULT_STORAGE_SIZE",
        )
        .unwrap_or_else(|_| {
            openshell_driver_kubernetes::DEFAULT_WORKSPACE_STORAGE_SIZE.to_string()
        }),
        default_runtime_class_name: std::env::var("OPENSHELL_K8S_DEFAULT_RUNTIME_CLASS_NAME")
            .unwrap_or_default(),
        sandbox_node_selector: parse_node_selector(args.sandbox_node_selector.as_deref())?,
        sandbox_tolerations: parse_tolerations(args.sandbox_tolerations.as_deref())?,
        sa_token_ttl_secs: args.sa_token_ttl_secs,
    })
    .await
    .into_diagnostic()?;

    info!(address = %args.bind_address, "Starting Kubernetes compute driver");
    tonic::transport::Server::builder()
        .add_service(ComputeDriverServer::new(ComputeDriverService::new(driver)))
        .serve(args.bind_address)
        .await
        .into_diagnostic()
}
