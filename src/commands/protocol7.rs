//! Native ASI payments. A finalized ordering block alone cannot prove payment.
use crate::config::{Config, NativeProfile, Protocol, is_hash};
use anyhow::{Context, Result, bail, ensure};
use node_cli::{DeployOptions, Endpoint, NodeHttp, RhoValue, UnsignedDeploy, vault};
use num_bigint::BigUint;
use serde_json::{Value, json};
use std::io::Write;
use std::time::Duration;

fn balance_term(address: &str) -> Result<String> {
    vault::validate_address(address)?;
    Ok(format!(
        r#"new return, wallet(`rho:rev:wallet`), reply in {{
  wallet!("balance", "{address}", *reply) |
  for (@answer <- reply) {{
    match answer {{
      (true, balance) => {{ return!(balance) }}
      _ => {{ return!(-1) }}
    }}
  }}
}}"#
    ))
}

fn transfer_term(to: &str, amount: &BigUint) -> Result<String> {
    vault::validate_address(to)?;
    vault::validate_amount(amount)?;
    ensure!(amount != &BigUint::default(), "Amount must be positive");
    Ok(format!(
        r#"new wallet(`rho:rev:wallet`), sender(`rho:system:deployerId`),
  result(`rho:system:deployId`), reply in {{
  wallet!("transfer", (*sender, "{to}", {amount}n), *reply) |
  for (@answer <- reply) {{
    match answer {{
      (true, _) => {{ result!(true) }}
      _ => {{ result!(false) }}
    }}
  }}
}}"#
    ))
}

fn options(status: &Value, price: Option<u64>, limit: Option<u64>) -> Result<(DeployOptions, u64)> {
    let minimum = vault::json_amount(&status["minPhloPrice"]).context("Invalid minPhloPrice")?;
    let minimum = u64::try_from(minimum)?.max(1);
    let price = price.unwrap_or(minimum);
    ensure!(price >= minimum, "PHLO_PRICE below the validator minimum");
    let cap = status["maxPhloLimit"]
        .as_i64()
        .filter(|n| *n > 0)
        .context("Invalid maxPhloLimit")? as u64;
    let limit = limit.unwrap_or(cap.min(20_000));
    ensure!(
        (1..=cap).contains(&limit),
        "PHLO_LIMIT outside validator limits"
    );
    let allowance = price
        .checked_mul(limit)
        .context("Fee allowance exceeds u64")?;
    Ok((
        DeployOptions {
            phlo_price: price.into(),
            phlo_limit: limit,
            ..Default::default()
        },
        allowance,
    ))
}

fn block_hash(value: &Value) -> Result<&str> {
    value.get("blockInfo").unwrap_or(value)["blockHash"]
        .as_str()
        .filter(|h| is_hash(h))
        .context("Invalid block hash")
}

fn response_value(response: &Value, hash: &str) -> Result<Option<RhoValue>> {
    ensure!(
        block_hash(&response["block"])?.eq_ignore_ascii_case(hash),
        "Unexpected post-state hash"
    );
    let replies = response["expr"]
        .as_array()
        .context("Missing post-state results")?;
    match replies.as_slice() {
        [] => Ok(None),
        [reply] => Ok(Some(RhoValue::from_node_json(reply)?)),
        _ => bail!("Multiple post-state results"),
    }
}

struct Network<'a> {
    config: &'a Config,
    profile: &'a NativeProfile,
}

impl Network<'_> {
    async fn get(&self, endpoint: &Endpoint, path: &str) -> Result<Value> {
        let response = self
            .profile
            .http
            .get(format!("{endpoint}/api/{path}"))
            .send()
            .await?;
        ensure!(
            response.status().is_success(),
            "GET {path} returned {}",
            response.status()
        );
        Ok(response.json().await?)
    }

    async fn verify(&self, endpoint: &Endpoint, validator: bool) -> Result<Value> {
        let status = self.get(endpoint, "status").await?;
        ensure!(
            status["isReady"] == true
                && status["isValidator"] == validator
                && status["isReadOnly"] == !validator,
            "Endpoint is unavailable or has the wrong role"
        );
        ensure!(
            status["casperProtocolVersion"] == 7
                && status["accountingAuthorityVersion"] == 8
                && status["networkId"] == self.profile.network
                && status["shardId"] == self.profile.shard
                && status["nativeTokenDecimals"] == 18
                && status["nativeTokenSymbol"] == "ASI",
            "Protocol 7 network, shard, authority or native token mismatch"
        );
        let zero = self.get(endpoint, "blocks/0/0").await?;
        let genesis = zero.get(0).context("Missing genesis block")?;
        ensure!(
            genesis.get("blockInfo").unwrap_or(genesis)["blockNumber"] == 0
                && block_hash(genesis)?.eq_ignore_ascii_case(&self.profile.genesis),
            "Genesis block mismatch"
        );
        Ok(status)
    }

    async fn finalized_hash(&self) -> Result<String> {
        let block = self
            .get(
                &self.config.observer_http,
                "last-finalized-block?view=summary",
            )
            .await?;
        let info = block.get("blockInfo").unwrap_or(&block);
        ensure!(
            info["isFinalized"] == true,
            "Observer did not confirm block finality"
        );
        Ok(block_hash(info)?.to_owned())
    }

    async fn post_state(&self, path: &str, body: Value, hash: &str) -> Result<Option<RhoValue>> {
        let response = self
            .profile
            .http
            .post(format!("{}/api/{path}", self.config.observer_http))
            .json(&body)
            .send()
            .await?;
        ensure!(
            response.status().is_success(),
            "POST {path} returned {}",
            response.status()
        );
        response_value(&response.json().await?, hash)
    }

    async fn balance_at(&self, address: &str, hash: &str) -> Result<BigUint> {
        let term = balance_term(address)?;
        let reply = self
            .post_state(
                "explore-deploy-by-block-hash",
                json!({"term":term,"blockHash":hash,"usePreStateHash":false}),
                hash,
            )
            .await?
            .context("No native balance at the requested block")?;
        Ok(reply.as_amount()?)
    }

    async fn payment_reply(&self, id: &str, hash: &str) -> Result<Option<bool>> {
        let reply = self
            .post_state(
                "data-at-name-by-block-hash",
                json!({
                    "name": {"UnforgDeploy": {"data": id}},
                    "blockHash": hash,
                    "usePreStateHash": false
                }),
                hash,
            )
            .await?;
        reply
            .map(|value| value.as_bool().context("Invalid native payment reply"))
            .transpose()
    }

    async fn outcome(&self, id: &str) -> Result<Option<String>> {
        let validator = &self.config.validator_http;
        let response = self
            .profile
            .http
            .get(format!("{validator}/api/deploy-finalization-status/{id}"))
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        ensure!(
            response.status().is_success(),
            "Finalization returned {}",
            response.status()
        );
        let status: node_cli::f1r3fly_api::DeployFinalizationStatus = response.json().await?;
        match status.state.as_str() {
            "Pending" => return Ok(None),
            "Finalized" => (),
            "Failed" | "Expired" | "Rejected" => bail!("Deploy status is {}", status.state),
            _ => bail!("Unknown finalization status"),
        }
        let order = status
            .latest_block_hash
            .as_deref()
            .filter(|hash| is_hash(hash))
            .context("Missing ordering hash")?;
        let receipt = self
            .get(
                &self.config.observer_http,
                &format!("deploy/offered/{id}/receipt"),
            )
            .await?;
        ensure!(receipt["deployId"] == id, "Receipt deploy ID mismatch");
        match receipt["status"].as_str() {
            Some("pending" | "unknown" | "ordered") => return Ok(None),
            Some("executed" | "notRetained") => (),
            _ => bail!("Unrecognized or rejected receipt"),
        }
        ensure!(
            block_hash(&receipt)?.eq_ignore_ascii_case(order),
            "Receipt ordering hash mismatch"
        );
        ensure!(
            receipt["rejection"].is_null(),
            "Conflicting receipt rejection"
        );
        if receipt["status"] == "notRetained" {
            // The durable reply remains useful after the receipt cache expires.
            // It cannot reconstruct the execution outcome or the charge.
            let warning = "Full receipt no longer retained. Do not resubmit this payment.";
            ensure!(
                receipt["receipt"].is_null(),
                "Conflicting archived receipt. {warning}"
            );
            let hash = self.finalized_hash().await.context(warning)?;
            ensure!(
                !hash.eq_ignore_ascii_case(order),
                "Waiting for a later finalized block. {warning}"
            );
            let verdict = match self.payment_reply(id, &hash).await.context(warning)? {
                Some(true) => "positive",
                Some(false) => "negative",
                None => "unavailable",
            };
            bail!("Durable deploy reply at finalized block {hash}: {verdict}. {warning}");
        }
        let costs = &receipt["receipt"];
        let comm = costs["commPhlo"].as_u64().context("Missing commPhlo")?;
        let compute = costs["computePhlo"]
            .as_u64()
            .context("Missing computePhlo")?;
        match costs["outcome"].as_str() {
            Some("NotRun") => return Ok(None),
            Some("Completed") => (),
            Some("Exhausted" | "UserFailure" | "Conflicted" | "Overdrawn" | "Voided") => {
                bail!("Native execution failed with {}", costs["outcome"])
            }
            _ => bail!("Unknown execution outcome"),
        }

        // Settlement can become visible several finalized blocks after ordering.
        let hash = self.finalized_hash().await?;
        if hash.eq_ignore_ascii_case(order) {
            return Ok(None);
        }
        match self.payment_reply(id, &hash).await? {
            None => Ok(None),
            Some(false) => bail!("Native payment refused"),
            Some(true) => {
                println!("Ordering block: {order}");
                println!("Completed: {comm} COMM phlo, {compute} compute phlo");
                println!("Positive deploy reply at finalized block: {hash}");
                Ok(Some(hash))
            }
        }
    }

    async fn wait(&self, id: &str) -> Result<String> {
        let budget = Duration::from_secs(self.config.max_wait.into());
        tokio::time::timeout(budget, async {
            loop {
                if let Some(hash) = self.outcome(id).await? {
                    return Ok(hash);
                }
                tokio::time::sleep(Duration::from_secs(self.config.check_interval)).await;
            }
        })
        .await
        .context("Timed out waiting for native settlement")?
    }
}

pub async fn balance(config: &Config, profile: &NativeProfile, address: &str) -> Result<()> {
    let network = Network { config, profile };
    network
        .verify(&config.observer_http, false)
        .await
        .context("Observer check")?;
    let hash = network.finalized_hash().await?;
    let balance = network.balance_at(address, &hash).await?;
    println!("Wallet balance: {balance} dust");
    println!(
        "Native balance: {} ASI",
        vault::dust_to_tokens(&balance, 18)?
    );
    println!("Finalized block: {hash}");
    Ok(())
}

pub async fn send(
    config: &Config,
    profile: &NativeProfile,
    to: &str,
    amount: &BigUint,
) -> Result<()> {
    let term = transfer_term(to, amount)?;
    let network = Network { config, profile };
    let (wallet, key) = config.signing_wallet()?;
    network
        .verify(&config.observer_http, false)
        .await
        .context("Observer check")?;
    let before = network.finalized_hash().await?;
    let funds = network.balance_at(&wallet.address, &before).await?;
    let status = network
        .verify(&config.validator_http, true)
        .await
        .context("Validator check")?;
    let (options, allowance) = options(&status, profile.price, profile.limit)?;
    ensure!(
        funds >= amount + allowance,
        "Insufficient balance for amount and maximum fee"
    );
    let height = status["lastFinalizedBlockNumber"]
        .as_i64()
        .filter(|n| *n >= 0)
        .context("Invalid finalized height")?;
    let validator = NodeHttp::new(config.validator_http.clone())?;
    let deploy =
        UnsignedDeploy::new(term, &options, height, &profile.shard)?.sign(key.secret_key());
    let id = deploy.id();
    println!("Genesis: {}", profile.genesis);
    println!("Deploy ID: {id}");
    println!("Sending {amount} dust of ASI to {to} (maximum fee {allowance} dust)");
    std::io::stdout().flush()?;
    let guidance = || {
        format!(
            "Payment unconfirmed. Do not send again. Run reconcile --deploy-id {id} on genesis {}",
            profile.genesis
        )
    };
    validator.submit(&deploy).await.with_context(guidance)?;
    let hash = network.wait(&id).await.with_context(guidance)?;
    println!("Transfer complete.");
    for (role, address) in [("Sender", wallet.address.as_str()), ("Recipient", to)] {
        match network.balance_at(address, &hash).await {
            Ok(dust) => println!("{role} balance: {dust} dust"),
            Err(e) => eprintln!("{role} balance unavailable at {hash}: {e}"),
        }
    }
    Ok(())
}

pub async fn reconcile(config: &Config, id: &str) -> Result<()> {
    let Protocol::Native(profile) = &config.protocol else {
        bail!("Reconciliation requires PROTOCOL_VERSION=7");
    };
    ensure!(
        (100..=160).contains(&id.len())
            && id.len().is_multiple_of(2)
            && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid deploy ID"
    );
    let network = Network { config, profile };
    network
        .verify(&config.observer_http, false)
        .await
        .context("Observer check")?;
    network
        .verify(&config.validator_http, true)
        .await
        .context("Validator check")?;
    println!("Genesis: {}", profile.genesis);
    println!("Deploy ID: {id}");
    network
        .outcome(&id.to_ascii_lowercase())
        .await?
        .context("Payment pending. Keep this ID and do not resubmit")?;
    Ok(())
}
