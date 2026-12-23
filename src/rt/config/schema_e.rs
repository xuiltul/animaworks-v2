//! Enclave configuration sections (`core/enclave/config.py`, `core/config/schemas.py:1314-1315`).

use super::schema_a::default_true;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct EnclaveDatasetConfig {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub id_field: String,
    #[serde(default)]
    pub searchable_fields: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnclaveSsmTunnelConfig {
    #[serde(rename = "type", default = "enclave_tunnel_type_default")]
    pub r#type: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub target_instance_id: Option<String>,
    #[serde(default)]
    pub target_tag_name: Option<String>,
    #[serde(default)]
    pub aws_secret: String,
    #[serde(default = "enclave_plugin_path_default")]
    pub plugin_path: String,
    #[serde(default = "enclave_idle_shutdown_default")]
    pub idle_shutdown_s: i64,
    #[serde(default)]
    pub local_port: Option<i64>,
    #[serde(default = "enclave_local_port_count_default")]
    pub local_port_count: i64,
}

fn enclave_tunnel_type_default() -> String {
    "ssm_port_forward".to_string()
}
fn enclave_plugin_path_default() -> String {
    "/usr/local/bin/session-manager-plugin".to_string()
}
fn enclave_idle_shutdown_default() -> i64 {
    600
}
fn enclave_local_port_count_default() -> i64 {
    1
}

impl Default for EnclaveSsmTunnelConfig {
    fn default() -> Self {
        Self {
            r#type: enclave_tunnel_type_default(),
            region: String::new(),
            target_instance_id: None,
            target_tag_name: None,
            aws_secret: String::new(),
            plugin_path: enclave_plugin_path_default(),
            idle_shutdown_s: enclave_idle_shutdown_default(),
            local_port: None,
            local_port_count: enclave_local_port_count_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnclaveSqlSourceConfig {
    #[serde(default = "enclave_sql_driver_default")]
    pub driver: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "enclave_sql_port_default")]
    pub port: i64,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password_secret: String,
    #[serde(default = "default_true")]
    pub ssl: bool,
    #[serde(default)]
    pub ssl_ca: Option<String>,
    #[serde(default)]
    pub ssl_verify_identity: bool,
    #[serde(default)]
    pub tunnel: Option<EnclaveSsmTunnelConfig>,
    #[serde(default = "enclave_sql_max_rows_default")]
    pub max_rows: i64,
    #[serde(default = "enclave_sql_timeout_default")]
    pub timeout_s: i64,
    #[serde(default = "enclave_sql_cell_max_chars_default")]
    pub cell_max_chars: i64,
    #[serde(default)]
    pub app_key_secret: Option<String>,
    #[serde(default)]
    pub decrypt_columns: Vec<String>,
    #[serde(default)]
    pub session_variables: IndexMap<String, String>,
}

fn enclave_sql_driver_default() -> String {
    "mysql".to_string()
}
fn enclave_sql_port_default() -> i64 {
    3306
}
fn enclave_sql_max_rows_default() -> i64 {
    200
}
fn enclave_sql_timeout_default() -> i64 {
    30
}
fn enclave_sql_cell_max_chars_default() -> i64 {
    2000
}

impl Default for EnclaveSqlSourceConfig {
    fn default() -> Self {
        Self {
            driver: enclave_sql_driver_default(),
            host: String::new(),
            port: enclave_sql_port_default(),
            database: String::new(),
            user: String::new(),
            password_secret: String::new(),
            ssl: true,
            ssl_ca: None,
            ssl_verify_identity: false,
            tunnel: None,
            max_rows: enclave_sql_max_rows_default(),
            timeout_s: enclave_sql_timeout_default(),
            cell_max_chars: enclave_sql_cell_max_chars_default(),
            app_key_secret: None,
            decrypt_columns: Vec::new(),
            session_variables: IndexMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnclaveAwsSourceConfig {
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub aws_secret: String,
    #[serde(default)]
    pub log_groups: Vec<String>,
    #[serde(default)]
    pub pi_resource_id: Option<String>,
    #[serde(default)]
    pub rds_instance_id: Option<String>,
    #[serde(default)]
    pub s3_buckets: Vec<String>,
    #[serde(default = "enclave_aws_max_bytes_default")]
    pub max_bytes: i64,
}

fn enclave_aws_max_bytes_default() -> i64 {
    200_000
}

impl Default for EnclaveAwsSourceConfig {
    fn default() -> Self {
        Self {
            region: String::new(),
            aws_secret: String::new(),
            log_groups: Vec::new(),
            pi_resource_id: None,
            rds_instance_id: None,
            s3_buckets: Vec::new(),
            max_bytes: enclave_aws_max_bytes_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnclaveConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub socket_path: String,
    #[serde(default)]
    pub socket_group: String,
    #[serde(default)]
    pub entry_anima: String,
    #[serde(default)]
    pub allowed_peer_uids: Vec<i64>,
    #[serde(default = "enclave_max_concurrency_default")]
    pub max_concurrency: i64,
    #[serde(default)]
    pub request_timeout_s: i64,
    #[serde(default)]
    pub allowed_llm_credentials: Vec<String>,
    #[serde(default)]
    pub model_profiles: IndexMap<String, String>,
    #[serde(default)]
    pub default_model_profile: String,
    #[serde(default)]
    pub datasets: IndexMap<String, EnclaveDatasetConfig>,
    #[serde(default)]
    pub sql_sources: IndexMap<String, EnclaveSqlSourceConfig>,
    #[serde(default)]
    pub aws_sources: IndexMap<String, EnclaveAwsSourceConfig>,
    #[serde(default)]
    pub secrets_dir: Option<String>,
    #[serde(default = "enclave_raw_dir_default")]
    pub raw_dir: String,
    #[serde(default)]
    pub egress: Map<String, Value>,
    #[serde(default)]
    pub egress_probe: Vec<String>,
    #[serde(default = "enclave_egress_probe_timeout_default")]
    pub egress_probe_timeout_s: f64,
}

fn enclave_max_concurrency_default() -> i64 {
    2
}
fn enclave_raw_dir_default() -> String {
    "raw".to_string()
}
fn enclave_egress_probe_timeout_default() -> f64 {
    5.0
}

impl Default for EnclaveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            name: String::new(),
            socket_path: String::new(),
            socket_group: String::new(),
            entry_anima: String::new(),
            allowed_peer_uids: Vec::new(),
            max_concurrency: enclave_max_concurrency_default(),
            request_timeout_s: 0,
            allowed_llm_credentials: Vec::new(),
            model_profiles: IndexMap::new(),
            default_model_profile: String::new(),
            datasets: IndexMap::new(),
            sql_sources: IndexMap::new(),
            aws_sources: IndexMap::new(),
            secrets_dir: None,
            raw_dir: enclave_raw_dir_default(),
            egress: Map::new(),
            egress_probe: Vec::new(),
            egress_probe_timeout_s: enclave_egress_probe_timeout_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnclaveClientConfig {
    #[serde(default)]
    pub socket_path: String,
    #[serde(default)]
    pub allowed_animas: Vec<String>,
    #[serde(default = "enclave_client_timeout_default")]
    pub timeout_s: i64,
}

fn enclave_client_timeout_default() -> i64 {
    900
}

impl Default for EnclaveClientConfig {
    fn default() -> Self {
        Self {
            socket_path: String::new(),
            allowed_animas: Vec::new(),
            timeout_s: enclave_client_timeout_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enclave_dataclasses_match_v1_default_shapes() {
        let config = EnclaveConfig::default();
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(value["enabled"], false);
        assert_eq!(value["max_concurrency"], 2);
        assert_eq!(value["raw_dir"], "raw");
        assert_eq!(value["egress_probe_timeout_s"], 5.0);
        assert!(value["secrets_dir"].is_null());
        assert_eq!(value["egress"], serde_json::json!({}));

        let raw: EnclaveConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "sql_sources": {"main": {"host": "db", "database": "d", "user": "u",
                "password_secret": "p", "ssl": false, "port": 3307}},
            "datasets": {"records": {"path": "raw/r.jsonl", "id_field": "id"}},
            "egress": {"stages": [{"type": "iptables"}]}
        }))
        .unwrap();
        assert!(raw.enabled);
        assert_eq!(raw.sql_sources["main"].port, 3307);
        assert!(!raw.sql_sources["main"].ssl);
        assert_eq!(raw.datasets["records"].path, "raw/r.jsonl");
        assert_eq!(raw.egress["stages"][0]["type"], "iptables");

        let client: EnclaveClientConfig =
            serde_json::from_value(serde_json::json!({"socket_path": "/tmp/x.sock"})).unwrap();
        assert_eq!(client.socket_path, "/tmp/x.sock");
        assert!(client.allowed_animas.is_empty());
        assert_eq!(client.timeout_s, 900);
    }
}
