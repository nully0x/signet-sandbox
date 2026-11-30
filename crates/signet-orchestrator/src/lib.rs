use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use k8s_openapi::api::apps::v1::{Deployment, StatefulSet};
use k8s_openapi::api::core::v1::{ConfigMap, Namespace, Pod, Secret, Service};
use kube::api::{Api, AttachParams, ListParams, ObjectMeta, Patch, PatchParams, PostParams};
use kube::core::{ApiResource, DynamicObject};
use kube::{Client, Error};
use serde::Deserialize;
use serde_json::json;
use serde_yaml::Value;
use signet_core::env::{LightningImplementation, LightningInstance, NodeBackend};
use signet_core::versions::VersionCatalog;

mod reaper;
mod tls;

const BITCOIND_MANIFEST: &str = include_str!("../templates/bitcoind.yaml");
const SIGNER_MANIFEST: &str = include_str!("../templates/signer.yaml");
const FAUCET_MANIFEST: &str = include_str!("../templates/faucet.yaml");
const LND_MANIFEST: &str = include_str!("../templates/lnd.yaml");
const CLN_MANIFEST: &str = include_str!("../templates/cln.yaml");
const LND_MACAROON_PATH: &str = "/root/.lnd/data/chain/bitcoin/signet/admin.macaroon";
/// lncli's default `~/.lnd/tls.cert` no longer exists; the provisioned
/// leaf cert lives under /root/.lnd/tls and must be passed explicitly.
const LND_TLS_CERT_FLAG: &str = "--tlscertpath=/root/.lnd/tls/tls.crt";
const LND_WALLET_PASSWORD_KEY: &str = "LND_WALLET_PASSWORD";
const LND_REST_PORT: i32 = 8080;
const LND_GRPC_PORT: i32 = 10009;
const CLN_REST_PORT: i32 = 7572;
const LN_P2P_PORT: i32 = 9735;
const ELECTRS_MANIFEST: &str = include_str!("../templates/electrs.yaml");
const RBITCOIN_MANIFEST: &str = include_str!("../templates/rbitcoin.yaml");
const EXPLORER_MANIFEST: &str = include_str!("../templates/explorer.yaml");
const HTTPROUTE_MANIFEST: &str = include_str!("../templates/httproute.yaml");

const SECRET_NAME: &str = "signet-secrets";

/// Marks a namespace as a signet environment namespace.
pub const ENV_LABEL: &str = "signet.sandbox/environment";

/// RFC 3339 timestamp; past-due namespaces are reaped.
pub const EXPIRES_AT_ANNOTATION: &str = "signet.sandbox/expires-at";

const GATEWAY_NAME: &str = "signet-eg";
const GATEWAY_NAMESPACE: &str = "signet-platform";
// One published host-port window (20000-20399) shared by every
// per-env service; the k3d port maps in justfile cluster-up and
// signet-cli local.rs must cover it exactly. The k3d serverlb (one
// nginx) fails to start past roughly a thousand published ports, so
// capacity changes re-partition this window instead of appending
// ranges. It sits BELOW the ephemeral port range (32768-60999): inside
// it, any host service can permanently occupy a port and break every
// cluster port mapping.
//
// Partitions: electrs 20000-20099, explorer 20100-20199, lightning
// 20200-20399.
pub const ELECTRUM_PORT_BASE: i32 = 20000;
pub const ELECTRUM_PORT_MAX: i32 = 20099;

// Per-env explorer HTTP ports for env hosts that cannot carry
// subdomains (an IP or localhost): the explorer is exposed on its own
// port instead of an env-<id> hostname through the gateway. DNS env
// hosts skip this pool entirely; the gateway serves them on 80/443.
pub const EXPLORER_PORT_BASE: i32 = 20100;
pub const EXPLORER_PORT_MAX: i32 = 20199;

// Per-instance lightning TCP ports: REST on the port, gRPC on port + 1,
// p2p on port + 2 (one port triple per LND instance).
pub const LIGHTNING_PORT_BASE: i32 = 20200;
pub const LIGHTNING_PORT_MAX: i32 = 20399;

const DEFAULT_SIGNER_IMAGE: &str = "signet-signer:dev";

#[derive(Debug, Clone, Default)]
pub struct EnvComponents {
    pub node: NodeBackend,
    pub indexer: bool,
    pub faucet: bool,
    pub explorer: bool,
    pub lightning: Vec<LightningInstance>,
}

/// Optional per-env component. Adding a protocol is a new entry here plus a
/// template; `containers` maps every pod container to its platform-owned repo
/// so image patching finds it.
/// Versionable components: (key, repo, registry prefix). Registries:
/// upstream images live on docker.io (empty prefix); self-published ones
/// on the platform registry.
pub const VERSIONED_COMPONENTS: &[(&str, &str, &str)] = &[
    ("bitcoind", "bitcoin/bitcoin", "docker.io/"),
    ("rbitcoin", "rbitcoin", "ghcr.io/rbitcoin-org/"),
    ("electrs", "mempool/electrs", "docker.io/"),
    ("lnd", "lightninglabs/lnd", "docker.io/"),
    ("cln", "elementsproject/lightningd", "docker.io/"),
    ("explorer", "rbitcoin-space", "ghcr.io/nully0x/"),
];

pub struct ComponentSpec {
    pub key: &'static str,
    pub manifest: &'static str,
    pub repo: &'static str,
    pub default_tag: &'static str,
    /// Registry keys this component needs; auto-selected when a dependent is.
    pub deps: &'static [&'static str],
    /// Accepts a user image tag in the `versions` map.
    pub versionable: bool,
    /// Container names the resolved image is patched onto.
    pub containers: &'static [(&'static str, &'static str)],
    pub requested: fn(&EnvComponents) -> bool,
}

impl ComponentSpec {
    pub fn default_image(&self) -> String {
        format!("{}:{}", self.repo, self.default_tag)
    }
}

/// Order is dependency order: a selected component's deps appear before it.
pub const COMPONENTS: &[ComponentSpec] = &[
    ComponentSpec {
        key: "electrs",
        manifest: ELECTRS_MANIFEST,
        repo: "mempool/electrs",
        default_tag: "v3.3.0",
        deps: &[],
        versionable: true,
        containers: &[("electrs", "electrs")],
        requested: |c| c.indexer,
    },
    ComponentSpec {
        key: "faucet",
        manifest: FAUCET_MANIFEST,
        repo: "signet-faucet",
        default_tag: "dev",
        deps: &[],
        versionable: false,
        containers: &[("faucet", "signet-faucet")],
        requested: |c| c.faucet,
    },
    ComponentSpec {
        key: "explorer",
        manifest: EXPLORER_MANIFEST,
        repo: "rbitcoin-space",
        default_tag: "0.2.0",
        deps: &["electrs"],
        versionable: true,
        containers: &[("explorer", "rbitcoin-space")],
        requested: |c| c.explorer,
    },
];

fn selected_specs(components: &EnvComponents) -> Vec<&'static ComponentSpec> {
    // rbitcoin bundles Esplora and Electrum, so it needs no indexer; only
    // the explorer is provisioned beside it.
    if components.node == NodeBackend::Rbitcoin {
        return COMPONENTS
            .iter()
            .filter(|s| s.key == "explorer" && (s.requested)(components))
            .collect();
    }
    let mut wanted: Vec<&'static str> = COMPONENTS
        .iter()
        .filter(|s| (s.requested)(components))
        .map(|s| s.key)
        .collect();
    let mut i = 0;
    while i < wanted.len() {
        let spec = COMPONENTS
            .iter()
            .find(|s| s.key == wanted[i])
            .expect("selected key must exist in COMPONENTS");
        for dep in spec.deps {
            if !wanted.contains(dep) {
                wanted.push(dep);
            }
        }
        i += 1;
    }
    COMPONENTS
        .iter()
        .filter(|s| wanted.contains(&s.key))
        .collect()
}

fn validate_tag(tag: &str) -> Result<(), VersionError> {
    if tag.is_empty()
        || tag.len() > 64
        || !tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(VersionError::BadTag(tag.to_string()));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum VersionError {
    #[error("unknown component `{0}` (expected bitcoind, electrs, explorer, lnd, or cln)")]
    UnknownComponent(String),
    #[error("invalid image tag `{0}` (expected alphanumeric with . _ -)")]
    BadTag(String),
    #[error("{0}")]
    Incompatible(String),
}

/// Whether resolved images are versioned releases or local `:dev` builds.
/// Local builds carry `:dev`; CI publishes the catalog's versioned tags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ImageFlavor {
    #[default]
    Release,
    Dev,
}

/// Resolve the final image map for an environment: platform components
/// keep their local dev tags; versionable components resolve to
/// registry-qualified refs — the user's pin, or the catalog default.
/// Pinned versions must exist in the catalog and satisfy its
/// compatibility constraints.
pub fn resolve_images(
    catalog: &VersionCatalog,
    tags: &Option<BTreeMap<String, String>>,
    flavor: ImageFlavor,
) -> Result<BTreeMap<String, String>, VersionError> {
    if let Some(tags) = tags {
        for tag in tags.values() {
            validate_tag(tag)?;
        }
    }
    if let Err(message) = catalog.validate_selection(tags.as_ref().unwrap_or(&BTreeMap::new())) {
        return Err(VersionError::Incompatible(message));
    }
    let mut images = BTreeMap::from([
        ("signer".to_string(), DEFAULT_SIGNER_IMAGE.to_string()),
        ("faucet".to_string(), "signet-faucet:dev".to_string()),
    ]);
    for (component, repo, registry) in VERSIONED_COMPONENTS {
        let tag = tags
            .as_ref()
            .and_then(|tags| tags.get(*component))
            .map(String::as_str)
            .or_else(|| catalog.default_version(component))
            .ok_or_else(|| VersionError::UnknownComponent(component.to_string()))?;
        validate_tag(tag)?;
        // The explorer is the one platform-owned versioned image: local
        // builds use `:dev`, releases use the catalog tag.
        let image = if flavor == ImageFlavor::Dev && *component == "explorer" {
            format!("{repo}:dev")
        } else {
            format!("{registry}{repo}:{tag}")
        };
        images.insert(component.to_string(), image);
    }
    Ok(images)
}

fn patch_images(
    containers: &mut [k8s_openapi::api::core::v1::Container],
    images: &BTreeMap<String, String>,
) {
    for container in containers {
        if let Some(image) = images.get(&container.name) {
            container.image = Some(image.clone());
        }
    }
}

/// Component-keyed resolved images → container-keyed patch set. A pod's
/// container names are listed on its [`ComponentSpec`]; components without
/// a spec (bitcoind, signer) use their key as the container name.
fn container_images(images: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut patched = BTreeMap::new();
    for (key, image) in images {
        match COMPONENTS.iter().find(|s| s.key == key) {
            Some(spec) => {
                for (container, _) in spec.containers {
                    patched.insert(container.to_string(), image.clone());
                }
            }
            None => {
                patched.insert(key.clone(), image.clone());
            }
        }
    }
    patched
}

pub fn namespace_for(env_id: &str) -> String {
    format!("env-{env_id}")
}

/// The explorer manifest with the node-specific Esplora and Electrum
/// targets: rbitcoin serves both itself, Bitcoin Core reads mempool/electrs.
fn explorer_manifest(node: NodeBackend) -> String {
    let (rpc_host, esplora, electrum) = match node {
        NodeBackend::Bitcoind => ("bitcoind", "http://electrs:3000", "electrs:60401"),
        NodeBackend::Rbitcoin => ("rbitcoin", "http://rbitcoin:3000", "rbitcoin:60401"),
    };
    EXPLORER_MANIFEST
        .replace("EXPLORER_RPC_HOST", rpc_host)
        .replace("EXPLORER_ESPLORA_URL", esplora)
        .replace("EXPLORER_ELECTRUM_ADDR", electrum)
}

/// The explorer image for the chosen backend. rbitcoin's own Esplora sends
/// the chain-tip headers, so the released upstream image works there; the
/// Bitcoin Core path reads mempool/electrs and needs the patched platform
/// image built from `deploy/docker/Dockerfile.rbitcoin-space`.
fn explorer_images(
    node: NodeBackend,
    images: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut images = images.clone();
    if node == NodeBackend::Rbitcoin
        && let Some(image) = images.get("explorer").cloned()
    {
        images.insert(
            "explorer".to_string(),
            image.replacen("ghcr.io/nully0x/", "ghcr.io/smolcars/", 1),
        );
    }
    images
}

/// The block signer targets the chosen node. rbitcoin has no wallet, so the
/// signer pays the coinbase to a P2WPKH of its own key (`SIGNER_WALLETLESS`).
fn signer_manifest(node: NodeBackend) -> String {
    let (host, walletless) = match node {
        NodeBackend::Bitcoind => ("bitcoind", "false"),
        NodeBackend::Rbitcoin => ("rbitcoin", "true"),
    };
    SIGNER_MANIFEST
        .replace("SIGNER_RPC_HOST", host)
        .replace("SIGNER_WALLETLESS_VALUE", walletless)
}

/// The instance runs as a StatefulSet, so its pod name is stable. All
/// exec traffic (credential reads, cli commands) targets this name.
fn lightning_pod_name(
    instance: &str,
    implementation: LightningImplementation,
) -> Result<String, OrchestrateError> {
    Ok(format!(
        "{}-{instance}-0",
        lightning_service_prefix(implementation)?
    ))
}

/// In-cluster service name prefix of one implementation: the pod name
/// stem, the TLS secret prefix, and the mesh connect target all derive
/// from it. Only the two buildable implementations are supported.
fn lightning_service_prefix(
    implementation: LightningImplementation,
) -> Result<&'static str, OrchestrateError> {
    match implementation {
        LightningImplementation::Lnd => Ok("lnd"),
        LightningImplementation::Cln => Ok("cln"),
        other => Err(OrchestrateError::Exec(format!(
            "lightning implementation `{}` is not provisionable",
            other.as_str()
        ))),
    }
}

/// One instance's manifest with its name substituted; the public host
/// placeholder is filled in by the caller at apply time.
fn lightning_manifest(instance: &LightningInstance) -> Result<String, OrchestrateError> {
    match instance.implementation {
        LightningImplementation::Lnd => Ok(LND_MANIFEST.replace("LND_NAME", &instance.name)),
        LightningImplementation::Cln => Ok(CLN_MANIFEST.replace("CLN_NAME", &instance.name)),
        other => Err(OrchestrateError::Exec(format!(
            "lightning implementation `{}` has no manifest",
            other.as_str()
        ))),
    }
}

fn namespace_object(env_id: &str, expires_at: Option<DateTime<Utc>>) -> Namespace {
    let mut metadata = ObjectMeta {
        name: Some(namespace_for(env_id)),
        labels: Some(BTreeMap::from([(
            ENV_LABEL.to_string(),
            env_id.to_string(),
        )])),
        ..Default::default()
    };
    if let Some(ts) = expires_at {
        metadata.annotations = Some(BTreeMap::from([(
            EXPIRES_AT_ANNOTATION.to_string(),
            ts.to_rfc3339(),
        )]));
    }
    Namespace {
        metadata,
        spec: None,
        status: None,
    }
}

#[derive(Debug, Clone)]
pub struct EnvSecrets {
    pub signer_wif: String,
    pub signer_pubkey: String,
    pub signet_challenge: String,
    pub rpc_user: String,
    pub rpc_password: String,
    pub lnd_wallet_password: String,
}

#[derive(Debug, thiserror::Error)]
pub enum OrchestrateError {
    #[error("kubernetes api: {0}")]
    Kube(#[from] Error),
    #[error("manifest parse: {0}")]
    Manifest(#[from] serde_yaml::Error),
    #[error("manifest has no `kind`: {0}")]
    ManifestKind(String),
    #[error("faucet: {0}")]
    Faucet(String),
    #[error("invalid signet challenge hex: {0}")]
    BadChallenge(String),
    #[error("{0}")]
    Incompatible(String),
    #[error("pod exec failed: {0}")]
    Exec(String),
    #[error("lnd tls generation: {0}")]
    Tls(#[from] rcgen::Error),
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// lnd names its hex identity key `identity_pubkey` in getinfo output;
/// CLN calls the same value `id`. The bundle field is `node_id`.
fn parse_node_id(
    implementation: LightningImplementation,
    out: &[u8],
) -> Result<String, OrchestrateError> {
    let key = match implementation {
        LightningImplementation::Lnd => "identity_pubkey",
        LightningImplementation::Cln => "id",
        other => {
            return Err(OrchestrateError::Exec(format!(
                "lightning implementation `{}` is not provisionable",
                other.as_str()
            )));
        }
    };
    let json: serde_json::Value = serde_json::from_slice(out)
        .map_err(|e| OrchestrateError::Exec(format!("getinfo output is not JSON: {e}")))?;
    json.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| OrchestrateError::Exec(format!("getinfo has no {key}")))
}

/// Base cli invocation per implementation: signet network everywhere;
/// lncli additionally needs the provisioned cert path (lncli's default
/// `~/.lnd/tls.cert` no longer exists).
fn lightning_cli_base(implementation: LightningImplementation) -> Vec<&'static str> {
    match implementation {
        LightningImplementation::Lnd => ["lncli", "--network=signet", LND_TLS_CERT_FLAG].to_vec(),
        LightningImplementation::Cln => vec!["lightning-cli", "--network=signet"],
        _ => Vec::new(),
    }
}

fn parse_peer_keys(
    implementation: LightningImplementation,
    out: &[u8],
) -> Result<Vec<String>, OrchestrateError> {
    let key = match implementation {
        LightningImplementation::Lnd => "pub_key",
        LightningImplementation::Cln => "id",
        other => {
            return Err(OrchestrateError::Exec(format!(
                "lightning implementation `{}` is not provisionable",
                other.as_str()
            )));
        }
    };
    let json: serde_json::Value = serde_json::from_slice(out)
        .map_err(|e| OrchestrateError::Exec(format!("listpeers output is not JSON: {e}")))?;
    Ok(json
        .get("peers")
        .and_then(|v| v.as_array())
        .map(|peers| {
            peers
                .iter()
                .filter_map(|p| p.get(key).and_then(|k| k.as_str()))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default())
}

/// Reuse the unrestricted rune when one exists; mint only on first
/// need. Minting on every read would accumulate runes in the node's db.
fn parse_unrestricted_rune(out: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(out).ok()?;
    json.get("runes")
        .and_then(|v| v.as_array())
        .and_then(|runes| {
            runes
                .iter()
                .find(|r| {
                    r.get("restrictions")
                        .and_then(|v| v.as_array())
                        .is_some_and(|a| a.is_empty())
                })
                .and_then(|r| r.get("rune"))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
}

fn parse_minted_rune(out: &[u8]) -> Result<String, OrchestrateError> {
    let json: serde_json::Value = serde_json::from_slice(out)
        .map_err(|e| OrchestrateError::Exec(format!("createrune output is not JSON: {e}")))?;
    json.get("rune")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| OrchestrateError::Exec("createrune has no rune".into()))
}

fn write_compact_size(out: &mut Vec<u8>, len: usize) {
    if len < 253 {
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(253);
        out.extend_from_slice(&(len as u16).to_le_bytes());
    } else {
        out.push(254);
        out.extend_from_slice(&(len as u32).to_le_bytes());
    }
}

fn signet_magic(challenge_hex: &str) -> Result<String, OrchestrateError> {
    use sha2::{Digest, Sha256};
    let challenge = decode_hex(challenge_hex)
        .ok_or_else(|| OrchestrateError::BadChallenge(challenge_hex.into()))?;
    let mut msg = Vec::with_capacity(challenge.len() + 9);
    write_compact_size(&mut msg, challenge.len());
    msg.extend_from_slice(&challenge);
    let first = Sha256::digest(&msg);
    let second = Sha256::digest(first);
    Ok(encode_hex(&second[..4]))
}

fn faucet_fund_request(
    ns: &str,
    address: &str,
    amount_sat: u64,
) -> Result<http::Request<Vec<u8>>, OrchestrateError> {
    let uri = format!("/api/v1/namespaces/{ns}/services/http:faucet:8080/proxy/fund");
    let body = serde_json::json!({ "address": address, "amount_sat": amount_sat });
    http::Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.to_string().into_bytes())
        .map_err(|e| OrchestrateError::Faucet(format!("request build failed: {e}")))
}

fn explorer_hostname(env_host: &str, env_id: &str) -> String {
    format!("env-{env_id}.{env_host}")
}

/// Subdomains of an IP literal (or localhost) never resolve in DNS, so
/// those env hosts expose the explorer on a per-env port; DNS hosts
/// route `env-{id}.{host}` through the gateway.
fn explorer_ports_enabled(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || bare.parse::<std::net::IpAddr>().is_ok()
}

/// URL for one env's explorer, composed live from the env host. Port
/// hosts use `{scheme}://{host}:{port}`; DNS hosts route
/// `{scheme}://env-{id}.{host}` through the gateway. `None` when no
/// explorer is provisioned or no port backs it.
fn compose_explorer_url(
    port_mode: bool,
    url_scheme: &str,
    env_host: &str,
    ln_host: &str,
    requested: bool,
    env_id: &str,
    explorer_port: Option<u16>,
) -> Option<String> {
    if !requested {
        return None;
    }
    if port_mode {
        return explorer_port.map(|p| format!("{url_scheme}://{}:{p}", ln_host));
    }
    Some(format!(
        "{url_scheme}://{}",
        explorer_hostname(env_host, env_id)
    ))
}

// `--env-host` accepts `[scheme://]host`; a bare host rides plain HTTP.
fn split_url_base(base: &str) -> (String, String) {
    match base.split_once("://") {
        Some((scheme, host)) => (scheme.to_string(), host.to_string()),
        None => ("http".to_string(), base.to_string()),
    }
}

fn gateway_api(version: &str, kind: &str, plural: &str) -> ApiResource {
    ApiResource {
        group: "gateway.networking.k8s.io".to_string(),
        version: version.to_string(),
        api_version: format!("gateway.networking.k8s.io/{version}"),
        kind: kind.to_string(),
        plural: plural.to_string(),
    }
}

// The bundled CRD serves ReferenceGrant only as v1beta1 (storage+preferred);
// v1 routes would hit an unregistered path and get a plain-text 404.
fn reference_grant_api() -> ApiResource {
    gateway_api("v1beta1", "ReferenceGrant", "referencegrants")
}

fn gateway_object() -> DynamicObject {
    let mut gateway = DynamicObject::new(GATEWAY_NAME, &gateway_api("v1", "Gateway", "gateways"));
    gateway.metadata.namespace = Some(GATEWAY_NAMESPACE.to_string());
    gateway.data = serde_json::json!({
        "spec": {
            "gatewayClassName": "signet-eg",
            "listeners": [{
                "name": "http",
                "protocol": "HTTP",
                "port": 80,
                "allowedRoutes": { "namespaces": { "from": "All" } },
            }],
        }
    });
    gateway
}

fn route_grant_object(env_ns: &str) -> DynamicObject {
    let mut grant = DynamicObject::new(env_ns, &reference_grant_api());
    grant.metadata.namespace = Some(GATEWAY_NAMESPACE.to_string());
    grant.data = serde_json::json!({
        "spec": {
            "from": [{
                "group": "gateway.networking.k8s.io",
                "kind": "HTTPRoute",
                "namespace": env_ns,
            }],
            "to": [{ "group": "gateway.networking.k8s.io", "kind": "Gateway", "name": GATEWAY_NAME }],
        }
    });
    grant
}

fn route_document(hostname: &str) -> Result<DynamicObject, OrchestrateError> {
    let mut value = Orchestrator::parse_docs(HTTPROUTE_MANIFEST)?
        .into_iter()
        .next()
        .ok_or_else(|| OrchestrateError::ManifestKind("empty httproute template".into()))?;
    value["spec"]["hostnames"] =
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(hostname.to_string())]);
    Ok(serde_yaml::from_value(value)?)
}

/// Everything one environment's provisioning needs, in one place.
pub struct ProvisionParams<'a> {
    pub env_id: &'a str,
    pub secrets: &'a EnvSecrets,
    pub images: &'a BTreeMap<String, String>,
    pub components: EnvComponents,
    pub electrum_port: Option<u16>,
    pub explorer_port: Option<u16>,
    pub lightning: &'a [(LightningInstance, i32)],
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Clone)]
pub struct Orchestrator {
    client: Client,
    env_host: String,
    /// Host part of env_host (no scheme, no port): the name lightning
    /// endpoint URLs use, and the cert SAN when it is an IP or domain.
    ln_host: String,
    url_scheme: String,
    /// True when the env host cannot carry subdomains (an IP or
    /// localhost): the explorer is exposed on a per-env port instead of
    /// an env subdomain routed through the gateway.
    explorer_ports: bool,
}

impl Orchestrator {
    pub async fn connect(env_host: &str) -> Result<Self, OrchestrateError> {
        let (url_scheme, host) = split_url_base(env_host);
        let ln_host = host.split(':').next().unwrap_or_default().to_string();
        let explorer_ports = explorer_ports_enabled(&ln_host);
        Ok(Self {
            client: Client::try_default().await?,
            env_host: host,
            ln_host,
            url_scheme,
            explorer_ports,
        })
    }

    /// Whether explorer URLs ride per-env ports (IP/localhost env hosts).
    pub fn uses_explorer_ports(&self) -> bool {
        self.explorer_ports
    }

    /// Electrum endpoint for one env, composed live from the env host so
    /// remote clients reach the bootstrap host instead of a hardcoded
    /// localhost.
    pub fn indexer_endpoint(&self, electrum_port: Option<u16>) -> Option<String> {
        electrum_port.map(|p| format!("tcp://{}:{}", self.ln_host, p))
    }

    pub fn explorer_url(
        &self,
        requested: bool,
        env_id: &str,
        explorer_port: Option<u16>,
    ) -> Option<String> {
        compose_explorer_url(
            self.explorer_ports,
            &self.url_scheme,
            &self.env_host,
            &self.ln_host,
            requested,
            env_id,
            explorer_port,
        )
    }

    pub async fn create_environment(
        &self,
        params: &ProvisionParams<'_>,
    ) -> Result<(), OrchestrateError> {
        let env_id = params.env_id;
        let ns = namespace_for(env_id);

        if !self.explorer_ports {
            self.ensure_gateway().await?;
        }

        let namespace = namespace_object(env_id, params.expires_at);
        Api::<Namespace>::all(self.client.clone())
            .create(&PostParams::default(), &namespace)
            .await?;

        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(SECRET_NAME.to_string()),
                namespace: Some(ns.clone()),
                ..Default::default()
            },
            string_data: Some(BTreeMap::from([
                (
                    "SIGNER_KEY_WIF".to_string(),
                    params.secrets.signer_wif.clone(),
                ),
                (
                    "SIGNER_PUBKEY".to_string(),
                    params.secrets.signer_pubkey.clone(),
                ),
                (
                    "SIGNET_CHALLENGE".to_string(),
                    params.secrets.signet_challenge.clone(),
                ),
                (
                    "BITCOIN_RPC_USER".to_string(),
                    params.secrets.rpc_user.clone(),
                ),
                (
                    "BITCOIN_RPC_PASSWORD".to_string(),
                    params.secrets.rpc_password.clone(),
                ),
                (
                    "BITCOIN_RPC_COOKIE".to_string(),
                    format!(
                        "{}:{}",
                        params.secrets.rpc_user, params.secrets.rpc_password
                    ),
                ),
                (
                    "LND_WALLET_PASSWORD".to_string(),
                    params.secrets.lnd_wallet_password.clone(),
                ),
                (
                    "SIGNET_MAGIC".to_string(),
                    signet_magic(&params.secrets.signet_challenge)?,
                ),
            ])),
            ..Default::default()
        };
        Api::<Secret>::namespaced(self.client.clone(), &ns)
            .create(&PostParams::default(), &secret)
            .await?;

        let images = explorer_images(params.components.node, params.images);
        match params.components.node {
            NodeBackend::Bitcoind => {
                self.apply_manifest(&ns, BITCOIND_MANIFEST, &images).await?;
            }
            NodeBackend::Rbitcoin => {
                self.apply_manifest(&ns, RBITCOIN_MANIFEST, &images).await?;
            }
        }
        self.apply_manifest(&ns, &signer_manifest(params.components.node), &images)
            .await?;
        for spec in selected_specs(&params.components) {
            let manifest = if spec.key == "explorer" {
                explorer_manifest(params.components.node)
            } else {
                spec.manifest.to_string()
            };
            self.apply_manifest(&ns, &manifest, &images).await?;
        }
        for (instance, rest_port) in params.lightning {
            self.apply_lightning(&ns, instance, &images, *rest_port)
                .await?;
        }
        // lnd self-bootstraps: with --noseedbackup it creates and
        // unlocks its wallet on boot. Provisioning never waits for it —
        // connection bundles carry an instance only once its wallet
        // answers, and clients poll for that when they need lightning.
        if params.components.explorer {
            if let Some(port) = params.explorer_port {
                self.apply_explorer_lb(&ns, port).await?;
            } else {
                self.apply_explorer_route(&ns, env_id).await?;
            }
        }
        if let Some(port) = params.electrum_port {
            let app = match params.components.node {
                NodeBackend::Bitcoind => "electrs",
                NodeBackend::Rbitcoin => "rbitcoin",
            };
            self.apply_electrum_lb(&ns, app, port).await?;
        }
        if !self.explorer_ports && (params.components.explorer || params.electrum_port.is_some()) {
            self.ensure_route_grant(&ns).await?;
        }
        Ok(())
    }

    /// Apply one Lightning instance's TLS material, manifest, and
    /// LoadBalancer service. The template's name placeholder carries
    /// the instance name and the container image comes from the resolved
    /// versions map. The TLS secret is created once: a re-apply keeps the
    /// original certs, so client-pinned roots stay valid.
    async fn apply_lightning(
        &self,
        ns: &str,
        instance: &LightningInstance,
        images: &BTreeMap<String, String>,
        rest_port: i32,
    ) -> Result<(), OrchestrateError> {
        match instance.implementation {
            LightningImplementation::Lnd => self.apply_lnd(ns, instance, images, rest_port).await,
            LightningImplementation::Cln => self.apply_cln(ns, instance, images, rest_port).await,
            other => Err(OrchestrateError::Exec(format!(
                "lightning implementation `{}` is not provisionable",
                other.as_str()
            ))),
        }
    }

    async fn apply_lnd(
        &self,
        ns: &str,
        instance: &LightningInstance,
        images: &BTreeMap<String, String>,
        rest_port: i32,
    ) -> Result<(), OrchestrateError> {
        let instance_tls = tls::generate_instance_tls("lnd", &instance.name, ns, &self.ln_host)?;
        self.create_secret_once(
            ns,
            &format!("lnd-{}-tls", instance.name),
            [
                ("ca.crt".to_string(), instance_tls.ca_pem.clone()),
                ("tls.crt".to_string(), instance_tls.chain_pem.clone()),
                ("tls.key".to_string(), instance_tls.key_pem.clone()),
            ],
        )
        .await?;
        let manifest = lightning_manifest(instance)?;
        self.apply_manifest(ns, &manifest, images).await?;
        self.apply_lightning_lb(
            ns,
            "lnd",
            instance,
            rest_port,
            &[
                ("rest", 0, LND_REST_PORT),
                ("grpc", 1, LND_GRPC_PORT),
                ("p2p", 2, LN_P2P_PORT),
            ],
        )
        .await
    }

    async fn apply_cln(
        &self,
        ns: &str,
        instance: &LightningInstance,
        images: &BTreeMap<String, String>,
        rest_port: i32,
    ) -> Result<(), OrchestrateError> {
        let instance_tls = tls::generate_instance_tls("cln", &instance.name, ns, &self.ln_host)?;
        // The six-file set satisfies clnrest's generation check; only
        // server.pem/server-key.pem are served, the rest must merely
        // exist so clnrest keeps the pre-seeded material.
        self.create_secret_once(
            ns,
            &format!("cln-{}-tls", instance.name),
            [
                ("ca.pem".to_string(), instance_tls.ca_pem.clone()),
                ("ca-key.pem".to_string(), instance_tls.ca_key_pem.clone()),
                ("server.pem".to_string(), instance_tls.chain_pem.clone()),
                ("server-key.pem".to_string(), instance_tls.key_pem.clone()),
                ("client.pem".to_string(), instance_tls.client_pem.clone()),
                (
                    "client-key.pem".to_string(),
                    instance_tls.client_key_pem.clone(),
                ),
            ],
        )
        .await?;
        let manifest = lightning_manifest(instance)?;
        self.apply_manifest(ns, &manifest, images).await?;
        self.apply_lightning_lb(
            ns,
            "cln",
            instance,
            rest_port,
            &[
                ("rest", 0, CLN_REST_PORT),
                // The +1 slot of the allocated triple stays reserved but
                // unmapped: cln-grpc is disabled and no credential for it
                // rides the bundle. The uniform triple lets lnd and cln
                // instances mix without two pool layouts.
                ("p2p", 2, LN_P2P_PORT),
            ],
        )
        .await
    }

    /// Create one secret; an existing name is kept (409 on create).
    async fn create_secret_once(
        &self,
        ns: &str,
        name: &str,
        entries: impl IntoIterator<Item = (String, String)>,
    ) -> Result<(), OrchestrateError> {
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                namespace: Some(ns.to_string()),
                ..Default::default()
            },
            string_data: Some(entries.into_iter().collect()),
            ..Default::default()
        };
        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), ns);
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(Error::Api(api_error)) if api_error.code == 409 => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Exposure for one instance: a LoadBalancer service (klipper binds
    /// it on the node; the local k3d cluster publishes the same host
    /// ports) whose ports land on the node's listeners. Each entry is
    /// (listener name, host offset from rest_port, container port);
    /// offsets pin the p2p port to the allocated triple's third slot for
    /// every implementation.
    async fn apply_lightning_lb(
        &self,
        ns: &str,
        prefix: &str,
        instance: &LightningInstance,
        rest_port: i32,
        listeners: &[(&str, i32, i32)],
    ) -> Result<(), OrchestrateError> {
        let ports = listeners
            .iter()
            .map(
                |(name, host_offset, container_port)| k8s_openapi::api::core::v1::ServicePort {
                    name: Some(name.to_string()),
                    port: rest_port + host_offset,
                    target_port: Some(
                        k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(
                            *container_port,
                        ),
                    ),
                    protocol: Some("TCP".to_string()),
                    ..Default::default()
                },
            )
            .collect();
        let svc = Service {
            metadata: ObjectMeta {
                name: Some(format!("{prefix}-lb-{}", instance.name)),
                namespace: Some(ns.to_string()),
                ..Default::default()
            },
            spec: Some(k8s_openapi::api::core::v1::ServiceSpec {
                type_: Some("LoadBalancer".to_string()),
                selector: Some(BTreeMap::from([(
                    "app".to_string(),
                    format!("{prefix}-{}", instance.name),
                )])),
                ports: Some(ports),
                ..Default::default()
            }),
            status: None,
        };
        Api::<Service>::namespaced(self.client.clone(), ns)
            .create(&PostParams::default(), &svc)
            .await?;
        Ok(())
    }

    /// Public REST + gRPC addresses of one instance: the deployment's
    /// public host and the instance's LoadBalancer ports.
    pub fn lightning_rest_url(&self, rest_port: i32) -> String {
        format!("https://{}:{rest_port}", self.ln_host)
    }

    pub fn lightning_grpc_url(&self, rest_port: i32) -> String {
        format!("https://{}:{}", self.ln_host, rest_port + 1)
    }

    /// Peering URI of one instance: node id plus the host p2p port.
    pub fn lightning_node_uri(&self, rest_port: i32, node_id: &str) -> String {
        format!("{node_id}@{}:{}", self.ln_host, rest_port + 2)
    }

    /// Run one command in an instance's pod, returning stdout. A failing
    /// command must not return bytes: callers read the error as "not ready
    /// yet".
    async fn exec_in_pod(
        &self,
        env_id: &str,
        instance: &str,
        implementation: LightningImplementation,
        args: Vec<&str>,
    ) -> Result<Vec<u8>, OrchestrateError> {
        let ns = namespace_for(env_id);
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &ns);
        let pod = lightning_pod_name(instance, implementation)?;
        let command = args.join(" ");
        let mut attached = pods.exec(&pod, args, &AttachParams::default()).await?;
        let mut stdout = attached
            .stdout()
            .ok_or_else(|| OrchestrateError::Exec("no stdout".to_string()))?;
        let mut buf = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut buf)
            .await
            .map_err(|e| OrchestrateError::Exec(e.to_string()))?;
        // A failing command must not return bytes: callers read the
        // error as "not ready yet".
        let success = match attached.take_status() {
            Some(fut) => fut.await.and_then(|s| s.status).as_deref() == Some("Success"),
            None => false,
        };
        if !success {
            return Err(OrchestrateError::Exec(format!("{command} in {pod} failed")));
        }
        Ok(buf)
    }

    /// Read one file out of an instance's pod via exec.
    async fn read_pod_file(
        &self,
        env_id: &str,
        instance: &str,
        implementation: LightningImplementation,
        path: &str,
    ) -> Result<Vec<u8>, OrchestrateError> {
        self.exec_in_pod(env_id, instance, implementation, vec!["cat", path])
            .await
    }

    /// Per-instance credential: lnd's admin macaroon or a cln commando
    /// rune (minted via `createrune`; the old `commando-rune` name was
    /// removed in recent CLN releases). Fails while the node is still
    /// initializing — callers treat that as "not ready yet".
    pub async fn lightning_credential(
        &self,
        env_id: &str,
        instance: &str,
        implementation: LightningImplementation,
    ) -> Result<(String, String), OrchestrateError> {
        match implementation {
            LightningImplementation::Lnd => {
                let buf = self
                    .read_pod_file(env_id, instance, implementation, LND_MACAROON_PATH)
                    .await?;
                Ok(("macaroon".to_string(), encode_hex(&buf)))
            }
            LightningImplementation::Cln => {
                let cli = lightning_cli_base(implementation);
                // Reuse the unrestricted rune when one exists; minting on
                // every read would accumulate runes in the node's db.
                let shown = self
                    .exec_in_pod(
                        env_id,
                        instance,
                        implementation,
                        [cli.as_slice(), &["showrunes"]].concat(),
                    )
                    .await?;
                if let Some(rune) = parse_unrestricted_rune(&shown) {
                    return Ok(("rune".to_string(), rune));
                }
                let minted = self
                    .exec_in_pod(
                        env_id,
                        instance,
                        implementation,
                        [cli.as_slice(), &["createrune"]].concat(),
                    )
                    .await?;
                Ok(("rune".to_string(), parse_minted_rune(&minted)?))
            }
            other => Err(OrchestrateError::Exec(format!(
                "lightning implementation `{}` has no credential scheme",
                other.as_str()
            ))),
        }
    }

    /// The instance's TLS CA as hex of the PEM file bytes — the same
    /// bytes `xxd -p` produces. Public material; clients pin it as a
    /// root. Only the macaroon/rune is a secret.
    pub async fn lightning_tls_ca(
        &self,
        env_id: &str,
        instance: &str,
        implementation: LightningImplementation,
    ) -> Result<String, OrchestrateError> {
        let prefix = lightning_service_prefix(implementation)?;
        let ca_key = match implementation {
            LightningImplementation::Lnd => "ca.crt",
            LightningImplementation::Cln => "ca.pem",
            other => {
                return Err(OrchestrateError::Exec(format!(
                    "lightning implementation `{}` is not provisionable",
                    other.as_str()
                )));
            }
        };
        let ns = namespace_for(env_id);
        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &ns);
        let secret = secrets.get(&format!("{prefix}-{instance}-tls")).await?;
        secret
            .data
            .as_ref()
            .and_then(|entries| entries.get(ca_key))
            .map(|bytes| encode_hex(&bytes.0))
            .ok_or_else(|| {
                OrchestrateError::Exec(format!("secret {prefix}-{instance}-tls has no {ca_key}"))
            })
    }

    /// Identity public key (hex) of one instance's node, via its cli
    /// getinfo in the pod. Fails while the node is still initializing —
    /// callers treat that as "not ready yet".
    pub async fn lightning_node_id(
        &self,
        env_id: &str,
        instance: &str,
        implementation: LightningImplementation,
    ) -> Result<String, OrchestrateError> {
        let mut args = lightning_cli_base(implementation);
        args.push("getinfo");
        let buf = self
            .exec_in_pod(env_id, instance, implementation, args)
            .await?;
        parse_node_id(implementation, &buf)
    }

    /// Initiate one p2p connection between two instances of the same
    /// environment. Envs are isolated chains (the signet magic derives
    /// from the per-env challenge), so public signet seeds can never
    /// peer — sibling instances are the only reachable peers. The cli
    /// and the target's in-cluster name follow each side's
    /// implementation, so lnd and cln instances cross-connect.
    pub async fn lightning_connect_peer(
        &self,
        env_id: &str,
        instance: &str,
        implementation: LightningImplementation,
        peer_node_id: &str,
        peer_instance: &str,
        peer_implementation: LightningImplementation,
    ) -> Result<(), OrchestrateError> {
        let peer_prefix = lightning_service_prefix(peer_implementation)?;
        let target = format!("{peer_node_id}@{peer_prefix}-{peer_instance}:{LN_P2P_PORT}");
        let mut args = lightning_cli_base(implementation);
        args.extend(["connect", &target]);
        self.exec_in_pod(env_id, instance, implementation, args)
            .await?;
        Ok(())
    }

    /// Cross-connect every instance pair in one environment. Idempotent:
    /// pairs that are already peered are never re-connected (a repeated
    /// ConnectPeer makes lnd log an error). Returns the number of new
    /// connections initiated. Fails while any node is still initializing
    /// — callers treat that as "not ready yet" and retry.
    pub async fn mesh_lightning_peers(
        &self,
        env_id: &str,
        instances: &[(String, LightningImplementation)],
    ) -> Result<usize, OrchestrateError> {
        if instances.len() < 2 {
            return Ok(0);
        }
        let mut node_ids = Vec::with_capacity(instances.len());
        for (instance, implementation) in instances {
            node_ids.push(
                self.lightning_node_id(env_id, instance, *implementation)
                    .await?,
            );
        }
        let mut initiated = 0;
        for (a_idx, (a, a_impl)) in instances.iter().enumerate() {
            // Only connect pairs that are not peered yet: a repeated
            // ConnectPeer on a live connection makes lnd log an error
            // every reconcile pass (Polar checks first for the same
            // reason).
            let a_peers = self.lightning_peer_keys(env_id, a, *a_impl).await?;
            for ((b, b_impl), b_node_id) in instances.iter().zip(&node_ids).skip(a_idx + 1) {
                if a_peers.iter().any(|p| p == b_node_id) {
                    continue;
                }
                match self
                    .lightning_connect_peer(env_id, a, *a_impl, b_node_id, b, *b_impl)
                    .await
                {
                    Ok(()) => initiated += 1,
                    // A concurrent connect wins the race: already-peered
                    // is success. Any other error propagates for retry.
                    Err(e) => {
                        let peers = self.lightning_peer_keys(env_id, a, *a_impl).await?;
                        if !peers.iter().any(|p| p == b_node_id) {
                            return Err(e);
                        }
                    }
                }
            }
        }
        Ok(initiated)
    }

    /// Node ids of one instance's current p2p peers.
    pub async fn lightning_peer_keys(
        &self,
        env_id: &str,
        instance: &str,
        implementation: LightningImplementation,
    ) -> Result<Vec<String>, OrchestrateError> {
        let mut args = lightning_cli_base(implementation);
        args.push("listpeers");
        let buf = self
            .exec_in_pod(env_id, instance, implementation, args)
            .await?;
        parse_peer_keys(implementation, &buf)
    }

    /// Apply additional lightning instances into an existing env's
    /// namespace. `lnd_wallet_password` seeds the shared secret only when
    /// the key is absent — envs provisioned before the key existed must
    /// still accept new instances.
    pub async fn add_lightning_instances(
        &self,
        env_id: &str,
        instances: &[(LightningInstance, i32)],
        images: &BTreeMap<String, String>,
        lnd_wallet_password: &str,
    ) -> Result<(), OrchestrateError> {
        let ns = namespace_for(env_id);
        if instances
            .iter()
            .any(|(i, _)| i.implementation == LightningImplementation::Lnd)
        {
            self.ensure_lnd_wallet_password(&ns, lnd_wallet_password)
                .await?;
        }
        for (instance, rest_port) in instances {
            self.apply_lightning(&ns, instance, images, *rest_port)
                .await?;
        }
        Ok(())
    }

    /// Patch the env secret with a wallet password if the key is missing.
    /// Existing instances must keep the password their wallet was created
    /// with, so a present key is never touched.
    async fn ensure_lnd_wallet_password(
        &self,
        ns: &str,
        password: &str,
    ) -> Result<(), OrchestrateError> {
        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), ns);
        let secret = secrets.get(SECRET_NAME).await?;
        if secret
            .data
            .as_ref()
            .is_some_and(|data| data.contains_key(LND_WALLET_PASSWORD_KEY))
        {
            return Ok(());
        }
        let patch = Patch::Merge(json!({
            "stringData": { LND_WALLET_PASSWORD_KEY: password },
        }));
        secrets
            .patch(SECRET_NAME, &PatchParams::default(), &patch)
            .await?;
        Ok(())
    }

    pub async fn destroy_environment(&self, env_id: &str) -> Result<(), OrchestrateError> {
        self.delete_env_namespace(&namespace_for(env_id)).await
    }

    /// Whether the environment's namespace still exists. Handlers use this
    /// to reconcile rows whose cluster state a reap removed behind their back.
    pub async fn environment_exists(&self, env_id: &str) -> Result<bool, OrchestrateError> {
        let ns = Api::<Namespace>::all(self.client.clone())
            .get_opt(&namespace_for(env_id))
            .await?;
        Ok(ns.is_some())
    }

    /// Scale every workload in the environment namespace. `start` assumes
    /// one replica per workload, which is all the stack ever runs.
    pub async fn set_workload_replicas(
        &self,
        env_id: &str,
        replicas: i32,
    ) -> Result<(), OrchestrateError> {
        let ns = namespace_for(env_id);
        self.scale_all::<StatefulSet>(&ns, replicas).await?;
        self.scale_all::<Deployment>(&ns, replicas).await?;
        Ok(())
    }

    async fn scale_all<K>(&self, ns: &str, replicas: i32) -> Result<(), OrchestrateError>
    where
        K: kube::Resource<Scope = kube::core::NamespaceResourceScope>,
        K::DynamicType: Default,
        K: Clone + serde::de::DeserializeOwned + std::fmt::Debug,
    {
        let api = Api::<K>::namespaced(self.client.clone(), ns);
        for item in api.list(&ListParams::default()).await? {
            let Some(name) = item.meta().name.clone() else {
                continue;
            };
            api.patch(
                &name,
                &PatchParams::default(),
                &Patch::Strategic(&json!({ "spec": { "replicas": replicas } })),
            )
            .await?;
        }
        Ok(())
    }

    async fn ensure_gateway(&self) -> Result<(), OrchestrateError> {
        let namespaces = Api::<Namespace>::all(self.client.clone());
        if namespaces.get_opt(GATEWAY_NAMESPACE).await?.is_none() {
            namespaces
                .create(
                    &PostParams::default(),
                    &Namespace {
                        metadata: ObjectMeta {
                            name: Some(GATEWAY_NAMESPACE.to_string()),
                            ..Default::default()
                        },
                        spec: None,
                        status: None,
                    },
                )
                .await?;
        }
        let gateways = Api::<DynamicObject>::namespaced_with(
            self.client.clone(),
            GATEWAY_NAMESPACE,
            &gateway_api("v1", "Gateway", "gateways"),
        );
        if gateways.get_opt(GATEWAY_NAME).await?.is_none() {
            gateways
                .create(&PostParams::default(), &gateway_object())
                .await?;
        }
        Ok(())
    }

    async fn apply_explorer_route(&self, ns: &str, env_id: &str) -> Result<(), OrchestrateError> {
        let hostname = explorer_hostname(&self.env_host, env_id);
        let mut route = route_document(&hostname)?;
        route.metadata.namespace = Some(ns.to_string());
        Api::<DynamicObject>::namespaced_with(
            self.client.clone(),
            ns,
            &gateway_api("v1", "HTTPRoute", "httproutes"),
        )
        .create(&PostParams::default(), &route)
        .await?;
        Ok(())
    }

    // Electrum exposure for one env: a LoadBalancer Service whose port equals
    // the env's allocated electrum port (klipper binds it on the node; the
    // local k3d cluster publishes the same host ports). The selector names
    // the node's Electrum provider: electrs, or rbitcoin's built-in one.
    async fn apply_electrum_lb(
        &self,
        ns: &str,
        app: &str,
        port: u16,
    ) -> Result<(), OrchestrateError> {
        let svc = Service {
            metadata: ObjectMeta {
                name: Some("electrs-lb".to_string()),
                namespace: Some(ns.to_string()),
                ..Default::default()
            },
            spec: Some(k8s_openapi::api::core::v1::ServiceSpec {
                type_: Some("LoadBalancer".to_string()),
                selector: Some(BTreeMap::from([("app".to_string(), app.to_string())])),
                ports: Some(vec![k8s_openapi::api::core::v1::ServicePort {
                    port: port as i32,
                    target_port: Some(
                        k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(60401),
                    ),
                    protocol: Some("TCP".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            status: None,
        };
        Api::<Service>::namespaced(self.client.clone(), ns)
            .create(&PostParams::default(), &svc)
            .await?;
        Ok(())
    }

    // Explorer exposure for one env without a DNS name: a LoadBalancer
    // Service whose port equals the env's allocated explorer port
    // (klipper binds it on the node; the local k3d cluster publishes
    // the same host ports).
    async fn apply_explorer_lb(&self, ns: &str, port: u16) -> Result<(), OrchestrateError> {
        let svc = Service {
            metadata: ObjectMeta {
                name: Some("explorer-lb".to_string()),
                namespace: Some(ns.to_string()),
                ..Default::default()
            },
            spec: Some(k8s_openapi::api::core::v1::ServiceSpec {
                type_: Some("LoadBalancer".to_string()),
                selector: Some(BTreeMap::from([(
                    "app".to_string(),
                    "explorer".to_string(),
                )])),
                ports: Some(vec![k8s_openapi::api::core::v1::ServicePort {
                    port: port as i32,
                    target_port: Some(
                        k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(8080),
                    ),
                    protocol: Some("TCP".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            status: None,
        };
        Api::<Service>::namespaced(self.client.clone(), ns)
            .create(&PostParams::default(), &svc)
            .await?;
        Ok(())
    }

    async fn ensure_route_grant(&self, env_ns: &str) -> Result<(), OrchestrateError> {
        let grants = Api::<DynamicObject>::namespaced_with(
            self.client.clone(),
            GATEWAY_NAMESPACE,
            &reference_grant_api(),
        );
        if grants.get_opt(env_ns).await?.is_none() {
            grants
                .create(&PostParams::default(), &route_grant_object(env_ns))
                .await?;
        }
        Ok(())
    }

    pub async fn core_ready(
        &self,
        env_id: &str,
        node: NodeBackend,
    ) -> Result<bool, OrchestrateError> {
        let ns = namespace_for(env_id);
        let name = match node {
            NodeBackend::Bitcoind => "bitcoind",
            NodeBackend::Rbitcoin => "rbitcoin",
        };
        let sts: Option<StatefulSet> = Api::<StatefulSet>::namespaced(self.client.clone(), &ns)
            .get(name)
            .await
            .ok();
        Ok(sts
            .and_then(|s| s.status)
            .and_then(|s| s.ready_replicas)
            .map(|n| n >= 1)
            .unwrap_or(false))
    }

    pub async fn rpc_credentials(
        &self,
        env_id: &str,
    ) -> Result<(String, String), OrchestrateError> {
        let ns = namespace_for(env_id);
        let secret = Api::<Secret>::namespaced(self.client.clone(), &ns)
            .get(SECRET_NAME)
            .await?;
        let data = secret.data.unwrap_or_default();
        let user = data.get("BITCOIN_RPC_USER");
        let pass = data.get("BITCOIN_RPC_PASSWORD");
        match (user, pass) {
            (Some(u), Some(p)) => Ok((
                String::from_utf8_lossy(&u.0).to_string(),
                String::from_utf8_lossy(&p.0).to_string(),
            )),
            _ => Err(OrchestrateError::ManifestKind(SECRET_NAME.to_string())),
        }
    }

    pub async fn faucet_fund(
        &self,
        env_id: &str,
        address: &str,
        amount_sat: u64,
    ) -> Result<String, OrchestrateError> {
        let ns = namespace_for(env_id);
        let request = faucet_fund_request(&ns, address, amount_sat)?;
        let text = self.client.request_text(request).await?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| OrchestrateError::Faucet(format!("bad faucet response: {e}")))?;
        let txid = value
            .get("txid")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| OrchestrateError::Faucet("faucet response missing txid".to_string()))?;
        Ok(txid.to_string())
    }

    fn parse_docs(manifest: &str) -> Result<Vec<Value>, OrchestrateError> {
        serde_yaml::Deserializer::from_str(manifest)
            .map(Value::deserialize)
            .collect::<Result<Vec<_>, _>>()
            .map_err(OrchestrateError::Manifest)
    }

    async fn apply_manifest(
        &self,
        ns: &str,
        manifest: &str,
        images: &BTreeMap<String, String>,
    ) -> Result<(), OrchestrateError> {
        let patch = container_images(images);
        for value in Self::parse_docs(manifest)? {
            let kind = value["kind"].as_str().ok_or_else(|| {
                let preview = serde_yaml::to_string(&value).unwrap_or_default();
                OrchestrateError::ManifestKind(preview.chars().take(40).collect())
            })?;
            match kind {
                "ConfigMap" => {
                    let mut cm: ConfigMap = serde_yaml::from_value(value)?;
                    cm.metadata.namespace = Some(ns.to_string());
                    Api::namespaced(self.client.clone(), ns)
                        .create(&PostParams::default(), &cm)
                        .await?;
                }
                "StatefulSet" => {
                    let mut sts: StatefulSet = serde_yaml::from_value(value)?;
                    sts.metadata.namespace = Some(ns.to_string());
                    if let Some(pod) = sts.spec.as_mut().and_then(|s| s.template.spec.as_mut()) {
                        patch_images(&mut pod.containers, &patch);
                    }
                    Api::namespaced(self.client.clone(), ns)
                        .create(&PostParams::default(), &sts)
                        .await?;
                }
                "Service" => {
                    let mut svc: Service = serde_yaml::from_value(value)?;
                    svc.metadata.namespace = Some(ns.to_string());
                    Api::namespaced(self.client.clone(), ns)
                        .create(&PostParams::default(), &svc)
                        .await?;
                }
                "PersistentVolumeClaim" => {
                    let mut pvc: k8s_openapi::api::core::v1::PersistentVolumeClaim =
                        serde_yaml::from_value(value)?;
                    pvc.metadata.namespace = Some(ns.to_string());
                    Api::namespaced(self.client.clone(), ns)
                        .create(&PostParams::default(), &pvc)
                        .await?;
                }
                "Deployment" => {
                    let mut dep: Deployment = serde_yaml::from_value(value)?;
                    dep.metadata.namespace = Some(ns.to_string());
                    if let Some(pod) = dep.spec.as_mut().and_then(|s| s.template.spec.as_mut()) {
                        patch_images(&mut pod.containers, &patch);
                    }
                    Api::namespaced(self.client.clone(), ns)
                        .create(&PostParams::default(), &dep)
                        .await?;
                }
                other => {
                    return Err(OrchestrateError::ManifestKind(other.to_string()));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
pub struct ManifestProbe {
    pub kind: String,
}

#[cfg(test)]
mod tests {
    use signet_core::env::LightningImplementation;

    #[test]
    fn lnd_manifest_mounts_the_instance_tls_secret() {
        let manifest = lightning_manifest(&LightningInstance {
            name: "ln-smoke".to_string(),
            implementation: LightningImplementation::Lnd,
        })
        .unwrap();
        assert!(manifest.contains("secretName: lnd-ln-smoke-tls"));
        assert!(manifest.contains("--tlscertpath=/root/.lnd/tls/tls.crt"));
        assert!(manifest.contains("--tlskeypath=/root/.lnd/tls/tls.key"));
        assert!(manifest.contains("--nobootstrap"));
        assert!(!manifest.contains("EXTRA_HOST"));
        assert!(!manifest.contains("tlsextra"));
    }

    #[test]
    fn cln_manifest_preseeds_the_clnrest_certs_and_skips_grpc() {
        let manifest = lightning_manifest(&LightningInstance {
            name: "ln-carol".to_string(),
            implementation: LightningImplementation::Cln,
        })
        .unwrap();
        assert!(manifest.contains("secretName: cln-ln-carol-tls"));
        assert!(manifest.contains("--clnrest-certs=/root/.lightning/rest-tls"));
        assert!(manifest.contains("--clnrest-host=0.0.0.0"));
        assert!(manifest.contains("--clnrest-port=7572"));
        assert!(
            !manifest.contains("--grpc-port"),
            "cln-grpc must stay disabled"
        );
        assert!(manifest.contains("LIGHTNINGD_NETWORK\n              value: signet"));
        assert!(manifest.contains("--bitcoin-rpcconnect=bitcoind"));
    }

    #[test]
    fn cln_manifests_parse_into_known_kinds() {
        for value in Orchestrator::parse_docs(CLN_MANIFEST).unwrap() {
            let probe: ManifestProbe = serde_yaml::from_value(value).unwrap();
            assert!(
                matches!(probe.kind.as_str(), "Service" | "StatefulSet"),
                "unexpected kind {}",
                probe.kind
            );
        }
    }

    #[test]
    fn exec_targets_the_statefulset_pod_per_implementation() {
        assert_eq!(
            lightning_pod_name("ln-alice", LightningImplementation::Lnd).unwrap(),
            "lnd-ln-alice-0"
        );
        assert_eq!(
            lightning_pod_name("ln-carol", LightningImplementation::Cln).unwrap(),
            "cln-ln-carol-0"
        );
        assert!(lightning_pod_name("x", LightningImplementation::Eclair).is_err());
    }

    #[test]
    fn getinfo_yields_the_identity_key_per_implementation() {
        let out = br#"{
            "version": "0.21.4-beta",
            "identity_pubkey": "02aa550000000000000000000000000000000000000000000000000000000000"
        }"#;
        assert_eq!(
            parse_node_id(LightningImplementation::Lnd, out).unwrap(),
            "02aa550000000000000000000000000000000000000000000000000000000000"
        );
        let out = br#"{
            "id": "03cc770000000000000000000000000000000000000000000000000000000000",
            "alias": "ln-carol"
        }"#;
        assert_eq!(
            parse_node_id(LightningImplementation::Cln, out).unwrap(),
            "03cc770000000000000000000000000000000000000000000000000000000000"
        );
    }

    #[test]
    fn malformed_getinfo_output_is_an_error() {
        assert!(parse_node_id(LightningImplementation::Lnd, b"{}").is_err());
        assert!(parse_node_id(LightningImplementation::Cln, b"{}").is_err());
        assert!(parse_node_id(LightningImplementation::Lnd, b"not json").is_err());
    }

    #[test]
    fn listpeers_yields_peer_keys_per_implementation() {
        let out = br#"{"peers": [{"pub_key": "02aa", "address": "10.42.0.21:9735"},
                             {"pub_key": "03bb", "address": "10.42.0.22:9735"}]}"#;
        assert_eq!(
            parse_peer_keys(LightningImplementation::Lnd, out).unwrap(),
            vec!["02aa", "03bb"]
        );
        let out = br#"{"peers": [{"id": "02aa", "connected": true},
                             {"id": "03bb", "connected": true}]}"#;
        assert_eq!(
            parse_peer_keys(LightningImplementation::Cln, out).unwrap(),
            vec!["02aa", "03bb"]
        );
    }

    #[test]
    fn listpeers_without_peers_is_empty() {
        assert_eq!(
            parse_peer_keys(LightningImplementation::Lnd, br#"{"peers": []}"#).unwrap(),
            Vec::<String>::new()
        );
        assert!(parse_peer_keys(LightningImplementation::Lnd, b"not json").is_err());
    }

    #[test]
    fn runes_reuse_the_unrestricted_one_and_minted_output_parses() {
        let shown = br#"{"runes": [
            {"rune": "restricted", "unique_id": "1", "restrictions": [{"alternatives": ["method#equals=listpeers"]}]},
            {"rune": "master", "unique_id": "0", "restrictions": []}
        ]}"#;
        assert_eq!(parse_unrestricted_rune(shown).as_deref(), Some("master"));

        let shown = br#"{"runes": [{"rune": "restricted", "unique_id": "1", "restrictions": [{"alternatives": []}]}]}"#;
        assert_eq!(parse_unrestricted_rune(shown), None);

        let minted = br#"{"rune": "AqxyVg", "unique_id": "2", "restrictions": [], "restrictionsstrings": []}"#;
        assert_eq!(parse_minted_rune(minted).unwrap(), "AqxyVg");
    }

    use super::*;

    #[test]
    fn signer_targets_follow_the_node_backend() {
        for (node, host, walletless) in [
            (NodeBackend::Bitcoind, "http://bitcoind:38332", "false"),
            (NodeBackend::Rbitcoin, "http://rbitcoin:38332", "true"),
        ] {
            let docs = Orchestrator::parse_docs(&signer_manifest(node)).unwrap();
            let deployment: Deployment = serde_yaml::from_value(docs[0].clone()).unwrap();
            let pod = deployment.spec.unwrap().template.spec.unwrap();
            let env = pod.containers[0].env.as_ref().unwrap();
            for (name, value) in [("BITCOIN_RPC_URL", host), ("SIGNER_WALLETLESS", walletless)] {
                assert!(
                    env.iter()
                        .any(|e| e.name == name && e.value.as_deref() == Some(value)),
                    "{name} for {node:?}"
                );
            }
        }
    }

    #[test]
    fn rbitcoin_backend_provisions_only_the_explorer() {
        let components = EnvComponents {
            node: NodeBackend::Rbitcoin,
            indexer: true,
            faucet: true,
            explorer: true,
            lightning: Vec::new(),
        };
        let keys: Vec<_> = selected_specs(&components).iter().map(|s| s.key).collect();
        assert_eq!(keys, vec!["explorer"]);
    }

    #[test]
    fn explorer_targets_follow_the_node_backend() {
        for (node, rpc_host, esplora, electrum) in [
            (
                NodeBackend::Bitcoind,
                "bitcoind",
                "http://electrs:3000",
                "electrs:60401",
            ),
            (
                NodeBackend::Rbitcoin,
                "rbitcoin",
                "http://rbitcoin:3000",
                "rbitcoin:60401",
            ),
        ] {
            let docs = Orchestrator::parse_docs(&explorer_manifest(node)).unwrap();
            let deployment: Deployment = serde_yaml::from_value(docs[0].clone()).unwrap();
            let pod = deployment.spec.unwrap().template.spec.unwrap();
            let env = pod.containers[0].env.as_ref().unwrap();
            for (name, value) in [
                ("SIGNET_RPC_HOST", rpc_host),
                ("SIGNET_ESPLORA_URL", esplora),
                ("SIGNET_ELECTRUM_ADDR", electrum),
            ] {
                assert!(
                    env.iter()
                        .any(|e| e.name == name && e.value.as_deref() == Some(value)),
                    "{name} for {node:?}"
                );
            }
        }
    }

    #[test]
    fn manifests_parse_into_known_kinds() {
        for manifest in [
            BITCOIND_MANIFEST,
            RBITCOIN_MANIFEST,
            SIGNER_MANIFEST,
            FAUCET_MANIFEST,
            ELECTRS_MANIFEST,
            EXPLORER_MANIFEST,
            HTTPROUTE_MANIFEST,
        ] {
            for value in Orchestrator::parse_docs(manifest).unwrap() {
                let probe: ManifestProbe = serde_yaml::from_value(value).unwrap();
                assert!(
                    matches!(
                        probe.kind.as_str(),
                        "ConfigMap"
                            | "StatefulSet"
                            | "Service"
                            | "Deployment"
                            | "HTTPRoute"
                            | "TCPRoute"
                    ),
                    "unexpected kind {}",
                    probe.kind
                );
            }
        }
    }

    #[test]
    fn parsed_configmaps_keep_trailing_newlines() {
        let docs = Orchestrator::parse_docs(BITCOIND_MANIFEST).unwrap();
        let cm: ConfigMap = serde_yaml::from_value(docs[0].clone()).unwrap();
        let conf = cm.data.unwrap().get("base.conf").unwrap().clone();
        assert!(
            conf.ends_with('\n'),
            "base.conf lost its trailing newline; appended settings would glue onto the last line"
        );
    }

    #[test]
    fn namespace_derivation_is_prefixed() {
        assert_eq!(namespace_for("9f2a1b"), "env-9f2a1b");
    }

    #[test]
    fn ttl_stamps_expires_at_annotation_on_namespace() {
        let expires = Utc::now() + chrono::Duration::seconds(1200);
        let ns = namespace_object("9f2a1b", Some(expires));
        let annotations = ns.metadata.annotations.unwrap();
        let raw = annotations
            .get(EXPIRES_AT_ANNOTATION)
            .expect("expires-at annotation");
        let parsed: DateTime<Utc> = DateTime::parse_from_rfc3339(raw).unwrap().into();
        assert_eq!(parsed, expires);
        assert_eq!(ns.metadata.name.as_deref(), Some("env-9f2a1b"));
    }

    #[test]
    fn no_ttl_leaves_namespace_annotations_off() {
        let ns = namespace_object("9f2a1b", None);
        assert!(ns.metadata.annotations.is_none());
    }

    #[test]
    fn faucet_fund_request_targets_service_proxy() {
        let request = faucet_fund_request(
            "env-abc123",
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx",
            5000,
        )
        .unwrap();
        assert_eq!(request.method(), "POST");
        assert_eq!(
            request.uri(),
            "/api/v1/namespaces/env-abc123/services/http:faucet:8080/proxy/fund"
        );
        let body: serde_json::Value = serde_json::from_slice(request.body()).unwrap();
        assert_eq!(
            body["address"],
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx"
        );
        assert_eq!(body["amount_sat"], 5000);
    }

    fn catalog() -> VersionCatalog {
        VersionCatalog::embedded()
    }

    #[test]
    fn resolve_images_defaults_without_request() {
        let images = resolve_images(&catalog(), &None, ImageFlavor::Release).unwrap();
        for (key, image) in [
            ("bitcoind", "docker.io/bitcoin/bitcoin:31.2"),
            ("rbitcoin", "ghcr.io/rbitcoin-org/rbitcoin:0.9.2"),
            ("signer", "signet-signer:dev"),
            ("faucet", "signet-faucet:dev"),
            ("electrs", "docker.io/mempool/electrs:v3.3.0"),
            ("explorer", "ghcr.io/nully0x/rbitcoin-space:0.2.0"),
            ("lnd", "docker.io/lightninglabs/lnd:v0.21.4-beta"),
        ] {
            assert_eq!(images.get(key).unwrap(), image, "{key}");
        }
    }

    #[test]
    fn dev_flavor_uses_local_explorer_tag() {
        let images = resolve_images(&catalog(), &None, ImageFlavor::Dev).unwrap();
        assert_eq!(images.get("explorer").unwrap(), "rbitcoin-space:dev");
        assert_eq!(
            images.get("electrs").unwrap(),
            "docker.io/mempool/electrs:v3.3.0"
        );
    }

    #[test]
    fn selected_specs_resolve_dependency_order() {
        let none = EnvComponents::default();
        assert!(selected_specs(&none).is_empty());

        let explorer_only = EnvComponents {
            explorer: true,
            ..Default::default()
        };
        let keys: Vec<_> = selected_specs(&explorer_only)
            .iter()
            .map(|s| s.key)
            .collect();
        assert_eq!(keys, vec!["electrs", "explorer"]);

        let faucet_only = EnvComponents {
            faucet: true,
            ..Default::default()
        };
        let keys: Vec<_> = selected_specs(&faucet_only).iter().map(|s| s.key).collect();
        assert_eq!(keys, vec!["faucet"]);
    }

    #[test]
    fn explorer_deployment_wires_bitcoind_and_electrs() {
        let docs = Orchestrator::parse_docs(&explorer_manifest(NodeBackend::Bitcoind)).unwrap();
        let deployment: Deployment = serde_yaml::from_value(docs[0].clone()).unwrap();
        let pod = deployment.spec.unwrap().template.spec.unwrap();
        assert_eq!(pod.containers.len(), 1);
        let container = &pod.containers[0];
        assert_eq!(container.name, "explorer");
        let env = container.env.as_ref().unwrap();
        for (name, value) in [
            ("LISTEN_ADDR", "0.0.0.0:8080"),
            ("DATA_DIR", "/data"),
            ("SIGNET_RPC_HOST", "bitcoind"),
            ("SIGNET_RPC_PORT", "38332"),
            ("SIGNET_ESPLORA_URL", "http://electrs:3000"),
            ("SIGNET_ELECTRUM_ADDR", "electrs:60401"),
            ("SIGNET_MEMPOOL_ENABLED", "true"),
        ] {
            assert!(
                env.iter()
                    .any(|e| e.name == name && e.value.as_deref() == Some(value)),
                "{name}"
            );
        }
        for (name, key) in [
            ("SIGNET_RPC_USER", "BITCOIN_RPC_USER"),
            ("SIGNET_RPC_PASSWORD", "BITCOIN_RPC_PASSWORD"),
        ] {
            let secret_ref = env
                .iter()
                .find(|e| e.name == name)
                .and_then(|e| e.value_from.as_ref())
                .and_then(|v| v.secret_key_ref.as_ref())
                .unwrap_or_else(|| panic!("{name} must come from the secret"));
            assert_eq!(secret_ref.name, SECRET_NAME);
            assert_eq!(secret_ref.key, key);
        }
        let probe = container
            .readiness_probe
            .as_ref()
            .unwrap()
            .http_get
            .as_ref()
            .unwrap();
        assert_eq!(probe.path.as_deref(), Some("/healthz"));
        assert_eq!(
            probe.port,
            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::String("http".into())
        );
        assert!(
            container
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.mount_path == "/data"),
            "DATA_DIR must be a mounted volume"
        );
    }

    #[test]
    fn electrs_container_reads_cookie_from_platform_secret() {
        let docs = Orchestrator::parse_docs(ELECTRS_MANIFEST).unwrap();
        let sts: StatefulSet = serde_yaml::from_value(docs[0].clone()).unwrap();
        let pod = sts.spec.unwrap().template.spec.unwrap();
        let container = &pod.containers[0];
        assert_eq!(container.name, "electrs");
        let args = container.command.as_ref().unwrap();
        for arg in [
            "--network=signet",
            "--jsonrpc-import",
            "--daemon-rpc-addr=bitcoind:38332",
            "--daemon-dir=/etc/electrs",
            "--electrum-rpc-addr=0.0.0.0:60401",
            "--http-addr=0.0.0.0:3000",
        ] {
            assert!(args.iter().any(|a| a == arg), "missing arg {arg}");
        }
        let cookie_volume = pod
            .volumes
            .as_ref()
            .and_then(|v| {
                v.iter().find(|v| {
                    v.secret
                        .as_ref()
                        .and_then(|s| s.secret_name.as_deref())
                        .is_some_and(|name| name == SECRET_NAME)
                })
            })
            .expect("cookie volume mounts signet-secrets");
        let mount = container
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == cookie_volume.name)
            .expect("cookie volume is mounted");
        assert_eq!(mount.mount_path, "/etc/electrs");
        let item = cookie_volume
            .secret
            .as_ref()
            .unwrap()
            .items
            .as_ref()
            .unwrap()
            .iter()
            .find(|i| i.key == "BITCOIN_RPC_COOKIE")
            .unwrap();
        assert_eq!(item.path, "signet/.cookie");
        let ports: Vec<_> = container
            .ports
            .as_ref()
            .unwrap()
            .iter()
            .map(|p| (p.name.as_deref(), p.container_port))
            .collect();
        assert!(ports.contains(&(Some("electrum"), 60401)));
        assert!(ports.contains(&(Some("http"), 3000)));
    }

    #[test]
    fn signet_magic_matches_bitcoind_derivation() {
        let challenge =
            "51210266c545524adda007692aae987b5c192ceabf17b2bf52f0e38d3ad76a8c76c5ad51ae";
        assert_eq!(
            signet_magic(challenge).unwrap(),
            "7b523e9e",
            "magic must equal Core's `Signet derived magic (message start)` for the challenge"
        );
        assert!(matches!(
            signet_magic("zz"),
            Err(OrchestrateError::BadChallenge(_))
        ));
    }

    #[test]
    fn compact_size_encoding_matches_core() {
        for (len, expected) in [
            (0u64, vec![0u8]),
            (252, vec![252]),
            (253, vec![253, 253, 0]),
            (65535, vec![253, 255, 255]),
            (65536, vec![254, 0, 0, 1, 0]),
        ] {
            let mut out = Vec::new();
            write_compact_size(&mut out, len as usize);
            assert_eq!(out, expected, "len {len}");
        }
    }

    #[test]
    fn explorer_version_pins_its_image() {
        let images = resolve_images(
            &catalog(),
            &Some(BTreeMap::from([(
                "explorer".to_string(),
                "0.2.0".to_string(),
            )])),
            ImageFlavor::Release,
        )
        .unwrap();
        let patch = container_images(&images);
        assert_eq!(
            patch.get("explorer").unwrap(),
            "ghcr.io/nully0x/rbitcoin-space:0.2.0"
        );

        let docs = Orchestrator::parse_docs(&explorer_manifest(NodeBackend::Bitcoind)).unwrap();
        let mut deployment: Deployment = serde_yaml::from_value(docs[0].clone()).unwrap();
        let pod = deployment
            .spec
            .as_mut()
            .unwrap()
            .template
            .spec
            .as_mut()
            .unwrap();
        patch_images(&mut pod.containers, &patch);
        let container = pod
            .containers
            .iter()
            .find(|c| c.name == "explorer")
            .unwrap();
        assert_eq!(
            container.image.as_deref(),
            Some("ghcr.io/nully0x/rbitcoin-space:0.2.0")
        );
    }

    #[test]
    fn rbitcoin_uses_the_upstream_explorer_image() {
        let images = resolve_images(&catalog(), &None, ImageFlavor::Release).unwrap();
        let patched = explorer_images(NodeBackend::Bitcoind, &images);
        assert_eq!(
            patched.get("explorer").unwrap(),
            "ghcr.io/nully0x/rbitcoin-space:0.2.0"
        );
        let upstream = explorer_images(NodeBackend::Rbitcoin, &images);
        assert_eq!(
            upstream.get("explorer").unwrap(),
            "ghcr.io/smolcars/rbitcoin-space:0.2.0"
        );
    }

    #[test]
    fn patch_images_renames_electrs_container_image() {
        let mut containers = vec![k8s_openapi::api::core::v1::Container {
            name: "electrs".into(),
            ..Default::default()
        }];
        let images = resolve_images(
            &catalog(),
            &Some(BTreeMap::from([(
                "electrs".to_string(),
                "v3.3.0".to_string(),
            )])),
            ImageFlavor::Release,
        )
        .unwrap();
        patch_images(&mut containers, &images);
        assert_eq!(
            containers[0].image.as_deref(),
            Some("docker.io/mempool/electrs:v3.3.0")
        );
    }

    #[test]
    fn resolve_images_versions_lnd_and_explorer_tags() {
        let tags = Some(BTreeMap::from([
            ("explorer".to_string(), "0.2.0".to_string()),
            ("lnd".to_string(), "v0.20.5-beta".to_string()),
        ]));
        let images = resolve_images(&catalog(), &tags, ImageFlavor::Release).unwrap();
        assert_eq!(
            images.get("explorer").unwrap(),
            "ghcr.io/nully0x/rbitcoin-space:0.2.0"
        );
        assert_eq!(
            images.get("lnd").unwrap(),
            "docker.io/lightninglabs/lnd:v0.20.5-beta"
        );
        assert_eq!(images.get("signer").unwrap(), "signet-signer:dev");
    }

    #[test]
    fn resolve_images_defaults_cln_to_the_upstream_image() {
        let images = resolve_images(&catalog(), &None, ImageFlavor::Release).unwrap();
        assert_eq!(
            images.get("cln").unwrap(),
            "docker.io/elementsproject/lightningd:v26.06.10"
        );
    }

    #[test]
    fn resolve_images_rejects_unknown_component() {
        for component in ["nginx", "faucet", "signer"] {
            let tags = Some(BTreeMap::from([(component.to_string(), "1.0".to_string())]));
            assert!(
                matches!(
                    resolve_images(&catalog(), &tags, ImageFlavor::Release),
                    Err(VersionError::Incompatible(_))
                ),
                "{component}"
            );
        }
    }

    #[test]
    fn resolve_images_rejects_versions_outside_the_catalog() {
        let tags = Some(BTreeMap::from([(
            "bitcoind".to_string(),
            "28.1".to_string(),
        )]));
        let err = resolve_images(&catalog(), &tags, ImageFlavor::Release).unwrap_err();
        assert!(err.to_string().contains("unknown version"), "{err}");
    }

    #[test]
    fn resolve_images_rejects_bad_tags() {
        for tag in ["", "a b", "$(id)", &"x".repeat(65)] {
            let tags = Some(BTreeMap::from([("bitcoind".to_string(), tag.to_string())]));
            assert!(
                matches!(
                    resolve_images(&catalog(), &tags, ImageFlavor::Release),
                    Err(VersionError::BadTag(_))
                ),
                "{tag:?}"
            );
        }
    }

    #[test]
    fn explorer_ports_follow_the_env_host_form() {
        for host in ["localhost", "127.0.0.1", "192.168.100.2", "[::1]"] {
            assert!(explorer_ports_enabled(host), "{host}");
        }
        for host in ["sandbox.example.com", "", "signet.internal"] {
            assert!(!explorer_ports_enabled(host), "{host}");
        }
    }

    #[test]
    fn explorer_urls_follow_the_exposure_mode() {
        assert_eq!(
            compose_explorer_url(
                false,
                "http",
                "sandbox.example.com",
                "sandbox.example.com",
                true,
                "9f2a1b",
                None,
            ),
            Some("http://env-9f2a1b.sandbox.example.com".to_string())
        );
        assert_eq!(
            compose_explorer_url(
                true,
                "http",
                "192.168.100.2",
                "192.168.100.2",
                true,
                "9f2a1b",
                Some(20100),
            ),
            Some("http://192.168.100.2:20100".to_string())
        );
        assert_eq!(
            compose_explorer_url(true, "http", "localhost", "localhost", true, "9f2a1b", None),
            None
        );
        assert_eq!(
            compose_explorer_url(
                false,
                "http",
                "sandbox.example.com",
                "sandbox.example.com",
                false,
                "9f2a1b",
                None,
            ),
            None
        );
    }

    #[test]
    fn explorer_hostname_routes_the_env_subdomain() {
        assert_eq!(
            explorer_hostname("localhost", "9f2a1b"),
            "env-9f2a1b.localhost"
        );
        assert_eq!(
            explorer_hostname("sandbox.signet.dev", "9f2a1b"),
            "env-9f2a1b.sandbox.signet.dev"
        );
    }

    #[test]
    fn split_url_base_schemes_the_env_host() {
        assert_eq!(
            split_url_base("localhost"),
            ("http".to_string(), "localhost".to_string())
        );
        assert_eq!(
            split_url_base("https://sandbox.signet.dev"),
            ("https".to_string(), "sandbox.signet.dev".to_string())
        );
    }

    #[test]
    fn gateway_object_serves_http_for_all_namespaces() {
        let gateway = serde_json::to_value(gateway_object()).unwrap();
        assert_eq!(gateway["metadata"]["name"], GATEWAY_NAME);
        assert_eq!(gateway["spec"]["gatewayClassName"], "signet-eg");
        let listener = &gateway["spec"]["listeners"][0];
        assert_eq!(listener["name"], "http");
        assert_eq!(listener["allowedRoutes"]["namespaces"]["from"], "All");
    }

    #[test]
    fn route_grant_bridges_the_env_namespace_to_the_gateway() {
        let grant = serde_json::to_value(route_grant_object("env-abc123")).unwrap();
        assert_eq!(grant["metadata"]["namespace"], GATEWAY_NAMESPACE);
        assert_eq!(grant["metadata"]["name"], "env-abc123");
        assert_eq!(grant["spec"]["from"][0]["kind"], "HTTPRoute");
        assert_eq!(grant["spec"]["from"][0]["namespace"], "env-abc123");
        assert_eq!(grant["spec"]["to"][0]["kind"], "Gateway");
        assert_eq!(grant["spec"]["to"][0]["name"], GATEWAY_NAME);
    }

    #[test]
    fn route_document_patches_hostname_and_targets_explorer() {
        let route = route_document("env-abc123.localhost").unwrap();
        assert_eq!(route.types.as_ref().unwrap().kind.as_str(), "HTTPRoute");
        assert_eq!(route.data["spec"]["hostnames"][0], "env-abc123.localhost");
        assert_eq!(route.data["spec"]["parentRefs"][0]["name"], GATEWAY_NAME);
        assert_eq!(
            route.data["spec"]["parentRefs"][0]["namespace"],
            GATEWAY_NAMESPACE
        );
        assert_eq!(
            route.data["spec"]["rules"][0]["backendRefs"][0]["name"],
            "explorer"
        );
    }
}
