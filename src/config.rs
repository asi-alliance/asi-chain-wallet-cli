use anyhow::{Context, Result, ensure};
use node_cli::{Endpoint, SigningKey, utils::CryptoUtils};
use std::{env, fs, path::Path, time::Duration};

use crate::models::{WalletIdentity, WalletInfo};

#[derive(Debug, Clone)]
pub enum Protocol {
    Classic { validator_grpc: Endpoint },
    Native(NativeProfile),
}

#[derive(Debug, Clone)]
pub struct NativeProfile {
    pub network: String,
    pub shard: String,
    pub genesis: String,
    pub price: Option<u64>,
    pub limit: Option<u64>,
    pub http: reqwest::Client,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub protocol: Protocol,
    pub validator_http: Endpoint,
    pub observer_http: Endpoint,
    pub output_dir: String,
    pub verbose_logs: bool,
    pub graphql_url: String,
    pub graphql_timeout: Duration,
    pub shard_id: Option<String>,
    pub expected_token_symbol: String,
    pub max_wait: u32,
    pub check_interval: u64,
}

pub fn is_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| env::var(key).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let required = |key: &str| get(key).with_context(|| format!("{key} is not set"));
        let positive = |key: &str, default: u64| -> Result<u64> {
            let value = get(key)
                .map(|s| s.parse::<u64>())
                .transpose()
                .with_context(|| format!("Invalid {key}"))?
                .unwrap_or(default);
            ensure!(value > 0, "{key} must be greater than zero");
            Ok(value)
        };
        let connect_timeout = Duration::from_secs(positive("NODE_CONNECT_TIMEOUT_SECONDS", 10)?);
        let timeout = Duration::from_secs(positive("NODE_TIMEOUT_SECONDS", 30)?);
        let ca = get("NODE_CA_CERT")
            .map(fs::read)
            .transpose()
            .context("Cannot read NODE_CA_CERT")?;
        let endpoint = |url_key: &str, host_key: &str, port_key: &str| -> Result<Endpoint> {
            let url = match get(url_key) {
                Some(url) => url,
                None => {
                    let host = required(host_key)?;
                    let port = required(port_key)?
                        .parse::<u16>()
                        .with_context(|| format!("Invalid {port_key}"))?;
                    ensure!(port > 0, "{port_key} must be greater than zero");
                    let host = if host.contains(':') && !host.starts_with('[') {
                        format!("[{host}]")
                    } else {
                        host
                    };
                    format!("http://{host}:{port}")
                }
            };
            let parsed = Endpoint::parse(&url)?
                .with_connect_timeout(connect_timeout)
                .with_request_timeout(timeout);
            Ok(match &ca {
                Some(pem) => parsed.with_ca_certificates(pem.clone())?,
                None => parsed,
            })
        };
        let max_wait = u32::try_from(positive("DEPLOY_MAX_WAIT_SECONDS", 480)?)
            .context("DEPLOY_MAX_WAIT_SECONDS exceeds u32")?;
        let check_interval = positive("DEPLOY_CHECK_INTERVAL_SECONDS", 5)?;
        ensure!(
            check_interval <= u64::from(max_wait),
            "Poll interval must not exceed the wait budget"
        );
        let expected_token_symbol = get("EXPECTED_TOKEN_SYMBOL").unwrap_or_else(|| "ASI".into());
        let protocol = match get("PROTOCOL_VERSION").as_deref() {
            None | Some("classic") => Protocol::Classic {
                validator_grpc: endpoint(
                    "VALIDATOR_GRPC_URL",
                    "VALIDATOR_HOST",
                    "VALIDATOR_GRPC_PORT",
                )?,
            },
            Some("7") => {
                let identity = |name| -> Result<String> {
                    let value = required(name)?;
                    ensure!(!value.is_empty() && value.trim() == value, "Invalid {name}");
                    Ok(value)
                };
                let genesis = identity("GENESIS_HASH")?;
                ensure!(is_hash(&genesis), "Invalid GENESIS_HASH");
                ensure!(expected_token_symbol == "ASI", "Protocol 7 requires ASI");
                // Custom post-state reads must honor the same trust roots and timeouts as submission.
                let mut http = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(connect_timeout)
                    .timeout(timeout);
                if let Some(pem) = &ca {
                    http = http.tls_built_in_root_certs(false);
                    for cert in reqwest::Certificate::from_pem_bundle(pem)? {
                        http = http.add_root_certificate(cert);
                    }
                }
                let optional = |key| get(key).map(|_| positive(key, 1)).transpose();
                Protocol::Native(NativeProfile {
                    network: identity("NETWORK_ID")?,
                    shard: identity("SHARD_ID")?,
                    genesis,
                    limit: optional("PHLO_LIMIT")?,
                    price: optional("PHLO_PRICE")?,
                    http: http.build()?,
                })
            }
            Some(_) => anyhow::bail!("PROTOCOL_VERSION must be classic or 7"),
        };
        Ok(Self {
            protocol,
            validator_http: endpoint(
                "VALIDATOR_HTTP_URL",
                "VALIDATOR_HOST",
                "VALIDATOR_HTTP_PORT",
            )?,
            observer_http: endpoint("OBSERVER_HTTP_URL", "OBSERVER_HOST", "OBSERVER_HTTP_PORT")?,
            output_dir: required("OUTPUT_DIR")?,
            verbose_logs: get("VERBOSE_LOGS")
                .unwrap_or_else(|| "false".into())
                .parse()
                .context("VERBOSE_LOGS must be true or false")?,
            graphql_url: get("GRAPHQL_URL").unwrap_or_default(),
            graphql_timeout: Duration::from_secs(positive("GRAPHQL_TIMEOUT_SECONDS", 30)?),
            shard_id: get("SHARD_ID"),
            expected_token_symbol,
            max_wait,
            check_interval,
        })
    }

    fn read_wallet<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        let path = Path::new(&self.output_dir).join("wallet_info.json");
        let json = fs::read(&path).with_context(|| format!("Failed to read {}", path.display()))?;
        serde_json::from_slice(&json).context("Invalid wallet_info.json")
    }

    pub fn wallet_identity(&self) -> Result<WalletIdentity> {
        let mut identity: WalletIdentity = self.read_wallet()?;
        identity.validate()?;
        Ok(identity)
    }

    pub fn signing_wallet(&self) -> Result<(WalletIdentity, SigningKey)> {
        let mut wallet: WalletInfo = self.read_wallet()?;
        wallet.identity.validate()?;
        let key = SigningKey::from_hex(&wallet.private_key)?;
        let public = CryptoUtils::serialize_public_key(&key.public_key(), false);
        ensure!(
            public == wallet.identity.public_key,
            "Wallet private key does not match its public key"
        );
        Ok((wallet.identity, key))
    }
}

impl WalletIdentity {
    fn validate(&mut self) -> Result<()> {
        let public: secp256k1::PublicKey = self
            .public_key
            .parse()
            .context("Invalid wallet public key")?;
        // Indexer filters compare the deployer's canonical hex representation.
        self.public_key = CryptoUtils::serialize_public_key(&public, false);
        ensure!(
            CryptoUtils::generate_vault_address(&self.public_key)? == self.address,
            "Wallet public key does not match its address"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    fn values() -> HashMap<&'static str, String> {
        [
            ("VALIDATOR_GRPC_URL", "http://localhost:40401"),
            ("VALIDATOR_HTTP_URL", "https://example.test/node"),
            ("OBSERVER_HTTP_URL", "http://localhost:40453"),
            ("OUTPUT_DIR", "credentials"),
        ]
        .into_iter()
        .map(|(k, v)| (k, v.into()))
        .collect()
    }
    #[test]
    fn explicit_urls_keep_base_paths_and_do_not_need_old_grpc_observer_port() {
        let env = values();
        let c = Config::from_lookup(|k| env.get(k).cloned()).unwrap();
        assert_eq!(c.validator_http.to_string(), "https://example.test/node");
        assert_eq!(c.observer_http.to_string(), "http://localhost:40453");
    }
    #[test]
    fn legacy_hosts_need_an_explicit_observer_http_port() {
        let mut env = values();
        env.remove("OBSERVER_HTTP_URL");
        env.insert("OBSERVER_HOST", "localhost".into());
        env.insert("OBSERVER_GRPC_PORT", "40452".into());
        assert!(Config::from_lookup(|k| env.get(k).cloned()).is_err());
        env.insert("OBSERVER_HTTP_PORT", "40453".into());
        assert!(Config::from_lookup(|k| env.get(k).cloned()).is_ok());
    }
    #[test]
    fn watch_only_wallet_loads_public_identity_but_signing_requires_matching_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = values();
        env.insert("OUTPUT_DIR", dir.path().to_str().unwrap().into());
        let config = Config::from_lookup(|k| env.get(k).cloned()).unwrap();
        let (secret, public) = CryptoUtils::generate_key_pair();
        let public = CryptoUtils::serialize_public_key(&public, false);
        let address = CryptoUtils::generate_vault_address(&public).unwrap();
        let path = dir.path().join("wallet_info.json");
        let mut record = serde_json::json!({"public_key": public, "address": address});
        let write = |data: &serde_json::Value| fs::write(&path, data.to_string()).unwrap();
        write(&record);
        assert_eq!(config.wallet_identity().unwrap().address, address);
        assert!(config.signing_wallet().is_err());
        record["private_key"] = "".into();
        write(&record);
        assert!(config.wallet_identity().is_ok());
        assert!(config.signing_wallet().is_err());

        record["private_key"] = CryptoUtils::serialize_private_key(&secret).into();
        write(&record);
        assert!(config.signing_wallet().is_ok());
        let (other, _) = CryptoUtils::generate_key_pair();
        record["private_key"] = CryptoUtils::serialize_private_key(&other).into();
        write(&record);
        assert!(config.signing_wallet().is_err());
        record["address"] = "incorrect".into();
        write(&record);
        assert!(config.wallet_identity().is_err());
        assert!(config.signing_wallet().is_err());
    }

    #[test]
    fn public_identity_rejects_invalid_curve_points_and_normalizes_indexer_keys() {
        let (_, public) = CryptoUtils::generate_key_pair();
        let canonical = CryptoUtils::serialize_public_key(&public, false);
        let address = CryptoUtils::generate_vault_address(&canonical).unwrap();
        for encoded in [
            canonical.to_uppercase(),
            CryptoUtils::serialize_public_key(&public, true),
        ] {
            let mut identity = WalletIdentity {
                public_key: encoded,
                address: address.clone(),
            };
            identity.validate().unwrap();
            assert_eq!(identity.public_key, canonical);
        }
        // The address helper hashes bytes 1..65 and never validates the curve
        // point or the SEC1 prefix. An address match alone is insufficient.
        let mut invalid = WalletIdentity {
            public_key: format!("05{}", &canonical[2..]),
            address,
        };
        assert!(invalid.validate().is_err());
        let invalid_public = format!("04{}", "00".repeat(64));
        let mut invalid = WalletIdentity {
            address: CryptoUtils::generate_vault_address(&invalid_public).unwrap(),
            public_key: invalid_public,
        };
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn invalid_polling_budgets_fail_before_a_deploy() {
        for (key, value) in [
            ("DEPLOY_MAX_WAIT_SECONDS", "0"),
            ("DEPLOY_CHECK_INTERVAL_SECONDS", "0"),
            ("DEPLOY_CHECK_INTERVAL_SECONDS", "481"),
            ("NODE_TIMEOUT_SECONDS", "0"),
            ("GRAPHQL_TIMEOUT_SECONDS", "0"),
        ] {
            let mut env = values();
            env.insert(key, value.into());
            assert!(Config::from_lookup(|k| env.get(k).cloned()).is_err());
        }
    }
}
