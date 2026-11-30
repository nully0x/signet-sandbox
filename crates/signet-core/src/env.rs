use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, JsonSchema, Serialize, Deserialize)]
pub struct CreateParams {
    pub name: String,
    /// The node the environment runs. Bitcoin Core is the default; the
    /// rbitcoin node self-hosts Esplora and Electrum and is on-chain only.
    #[serde(default)]
    pub node: NodeBackend,
    #[serde(default)]
    pub block_policy: Option<BlockPolicy>,
    #[serde(default)]
    pub components: Components,
    #[serde(default)]
    pub versions: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub ttl_secs: Option<i64>,
}

/// The node implementation a sandbox runs. `rbitcoin` bundles its own
/// Esplora and Electrum, so it needs no indexer, signer, faucet or
/// Lightning; `bitcoind` is Bitcoin Core and pairs with mempool/electrs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeBackend {
    #[default]
    Bitcoind,
    Rbitcoin,
}

impl NodeBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bitcoind => "bitcoind",
            Self::Rbitcoin => "rbitcoin",
        }
    }

    /// Read the stored column; anything but `rbitcoin` is Bitcoin Core.
    pub fn from_db(value: &str) -> Self {
        match value {
            "rbitcoin" => Self::Rbitcoin,
            _ => Self::Bitcoind,
        }
    }
}

#[derive(Debug, Clone, Default, JsonSchema, Serialize, Deserialize)]
pub struct Components {
    #[serde(default)]
    pub explorer: bool,
    #[serde(default)]
    pub indexer: bool,
    #[serde(default)]
    pub faucet: bool,
    /// Named Lightning instances: a list, never a single object.
    #[serde(default)]
    pub lightning: Vec<LightningInstance>,
}

/// Lightning implementations in the type space. Only `lnd` is
/// buildable in v1 — provisioning rejects the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LightningImplementation {
    Lnd,
    Cln,
    Eclair,
    LdkNode,
}

impl LightningImplementation {
    pub fn as_str(&self) -> &'static str {
        match self {
            LightningImplementation::Lnd => "lnd",
            LightningImplementation::Cln => "cln",
            LightningImplementation::Eclair => "eclair",
            LightningImplementation::LdkNode => "ldk_node",
        }
    }
}

/// One named Lightning instance: a list, never a single object.
#[derive(Debug, Clone, PartialEq, Eq, JsonSchema, Serialize, Deserialize)]
pub struct LightningInstance {
    pub name: String,
    pub implementation: LightningImplementation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Serialize, Deserialize)]
pub enum BlockPolicy {
    #[serde(rename = "interval_30s")]
    Interval30s,
    #[serde(rename = "on_demand")]
    OnDemand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvStatus {
    Provisioning,
    Ready,
    Stopped,
    Expired,
    Destroyed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Environment {
    pub id: String,
    pub npub_owner: String,
    pub workspace_id: Option<String>,
    pub status: EnvStatus,
    pub block_policy: BlockPolicy,
    pub signet_challenge: String,
    pub rpc_endpoint: Option<String>,
    pub electrum_port: Option<i32>,
    pub explorer_port: Option<i32>,
    pub faucet_endpoint: Option<String>,
    pub ttl_secs: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub current_snapshot_id: Option<String>,
}
