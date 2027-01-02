//! Runtime providers publish detached evidence. No runtime identifier can
//! select a debugger thread or grant an execution capability.
use anyhow::{ensure, Context, Result};
use clap::Args;
use ddb_api_client::{
    v2::{extension_payload::Payload, ListExtensionStatesRequest, PageRequest},
    ClientConfig, DdbClient,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn uri(provider: &str) -> String {
    format!("urn:ddb:runtime:v1:{provider}")
}

pub(crate) fn schema() -> Value {
    serde_json::from_str(include_str!("runtime.schema.json")).expect("valid runtime schema")
}

// Host-minted references expire on every replacement, including an identical
// sample after a reconnect. Never accept a reference supplied by a plugin.
pub(crate) fn prepare(value: &mut Value) -> Result<()> {
    let mut ids = BTreeSet::new();
    identifier(&value["sample"])?;
    let process_stop = value["stop_scope"] == "process";
    let units = value
        .get_mut("units")
        .and_then(Value::as_array_mut)
        .context("missing runtime units")?;
    ensure!(units.len() <= 256, "too many runtime units");
    let mut stops = BTreeSet::new();
    for unit in units {
        for key in ["id", "incarnation", "target", "kind", "state"] {
            identifier(&unit[key])?;
        }
        if let Some(thread) = unit.get("thread") {
            identifier(thread)?;
        }
        if let Some(binding) = unit.get("binding") {
            ensure!(process_stop, "native binding requires a process stop");
            for key in ["server", "session", "thread", "stop"] {
                identifier(&binding[key])?;
            }
            let key = ["server", "session", "thread", "stop"].map(|field| {
                binding[field]
                    .as_str()
                    .expect("validated identifier")
                    .to_owned()
            });
            ensure!(stops.insert(key), "ambiguous runtime stop");
        }
        ensure!(
            unit["name"].as_str().is_some_and(|s| !s.trim().is_empty()),
            "missing unit name"
        );
        let id = unit["id"].as_str().context("missing unit id")?;
        ensure!(ids.insert(id.to_owned()), "duplicate runtime unit");
        let fields = unit.as_object_mut().context("expected a runtime unit")?;
        ensure!(!fields.contains_key("ref"), "reserved runtime reference");
        fields.insert(
            "ref".into(),
            json!(uuid::Uuid::new_v4().simple().to_string()),
        );
    }
    let mut edges = BTreeSet::new();
    let mut outgoing = BTreeMap::new();
    for edge in value["links"].as_array().context("missing runtime links")? {
        identifier(&edge["kind"])?;
        let count = outgoing.entry(edge["from"].as_str()).or_insert(0);
        *count += 1;
        ensure!(*count <= 32, "too many relationships from one unit");
        for key in ["from", "to"] {
            ensure!(
                ids.contains(edge[key].as_str().unwrap_or("")),
                "dangling runtime link"
            );
        }
        ensure!(
            edges.insert((
                edge["from"].as_str(),
                edge["to"].as_str(),
                edge["kind"].as_str()
            )),
            "duplicate runtime link"
        );
    }
    Ok(())
}

fn identifier(value: &Value) -> Result<()> {
    ensure!(
        value.as_str().is_some_and(|s| !s.trim().is_empty()
            && s.len() <= 512
            && !s.chars().any(char::is_control)),
        "invalid runtime identifier"
    );
    Ok(())
}

#[derive(Args, Clone, Debug)]
pub(crate) struct Options {
    /// Backend URL. Supply a read token via DDB_API_TOKEN.
    #[arg(long)]
    endpoint: String,
    /// Limit the result to one runtime provider.
    #[arg(long)]
    provider: Option<String>,
    /// Inspect one exact capture using the reference from the list.
    #[arg(long = "ref")]
    reference: Option<String>,
    /// Require independent suspension. Detached providers cannot perform it.
    #[arg(long, requires = "reference")]
    hold: bool,
    #[arg(long)]
    json: bool,
}

pub(super) async fn fetch(
    endpoint: &str,
    provider: Option<String>,
    timeout: std::time::Duration,
) -> Result<Vec<Value>> {
    let mut config = ClientConfig::new(endpoint);
    config.request_timeout = timeout;
    config.bearer_token = std::env::var("DDB_API_TOKEN").ok();
    let client = DdbClient::new(config)?;
    let reply = client
        .list_extension_states(ListExtensionStatesRequest {
            extension_id: provider,
            page: Some(PageRequest {
                page_size: 64,
                page_token: None,
            }),
            ..Default::default()
        })
        .await?;
    ensure!(
        reply.page.and_then(|p| p.next_page_token).is_none(),
        "incomplete provider list"
    );
    let validator = jsonschema::draft202012::new(&schema()).context("invalid schema")?;
    let mut providers = Vec::new();
    for state in reply.extension_states {
        for payload in state.payloads {
            if payload.schema_uri != uri(&state.extension_id) {
                continue;
            }
            ensure!(
                payload.extension_id == state.extension_id
                    && payload.media_type == "application/json",
                "invalid runtime envelope"
            );
            let Some(Payload::PayloadJson(data)) = payload.payload else {
                anyhow::bail!("expected runtime JSON")
            };
            let mut snapshot: Value = serde_json::from_str(&data)?;
            ensure!(validator.is_valid(&snapshot), "invalid runtime snapshot");
            snapshot["provider"] = json!(state.extension_id);
            providers.push(snapshot);
        }
    }
    Ok(providers)
}

pub(crate) async fn run(options: Options) -> Result<()> {
    let providers = fetch(
        &options.endpoint,
        options.provider,
        std::time::Duration::from_secs(10),
    )
    .await?;
    let result = select(providers, options.reference.as_deref(), options.hold)?;
    if options.json || options.reference.is_some() {
        println!(
            "{}",
            if options.json {
                result.to_string()
            } else {
                serde_json::to_string_pretty(&result)?
            }
        );
    } else {
        for p in result["providers"].as_array().unwrap() {
            println!(
                "{}  sample={}  stop={}",
                p["provider"].as_str().unwrap(),
                p["sample"],
                p["stop_scope"]
            );
            for unit in p["units"].as_array().unwrap() {
                println!(
                    "  {}  {}  {}  {}",
                    unit["ref"].as_str().unwrap(),
                    unit["kind"],
                    unit["state"],
                    unit["name"]
                );
            }
            for gap in p["gaps"].as_array().unwrap() {
                println!("  gap  {gap}");
            }
        }
    }
    Ok(())
}

pub(super) fn resolve<'a>(providers: &'a [Value], key: &str) -> Result<(&'a Value, &'a Value)> {
    let mut matches = providers
        .iter()
        .flat_map(|p| {
            p["units"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |u| (p, u))
        })
        .filter(|(_, u)| u["ref"] == key);
    let (provider, unit) = matches
        .next()
        .context("stale runtime reference, list the units again")?;
    ensure!(matches.next().is_none(), "ambiguous runtime reference");
    Ok((provider, unit))
}

fn select(mut providers: Vec<Value>, reference: Option<&str>, hold: bool) -> Result<Value> {
    if let Some(key) = reference {
        let (_, unit) = resolve(&providers, key)?;
        ensure!(
            !hold,
            "independent hold is unsupported for detached runtime samples"
        );
        return Ok(unit.clone());
    }
    for p in &mut providers {
        for unit in p["units"].as_array_mut().context("invalid runtime units")? {
            unit.as_object_mut()
                .context("invalid runtime unit")?
                .remove("frames");
        }
    }
    ensure!(!providers.is_empty(), "no runtime providers available");
    Ok(json!({"providers":providers}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({"sample":"s","units":[{"id":"a","kind":"task","incarnation":"i","target":"p","name":"worker","state":"waiting"}],
          "links":[],"gaps":[],"stop_scope":"process"})
    }

    #[test]
    fn references_are_scoped_to_a_single_publication() {
        let mut first = sample();
        let mut second = sample();
        prepare(&mut first).unwrap();
        prepare(&mut second).unwrap();
        let key = first["units"][0]["ref"].as_str().unwrap();
        assert!(resolve(&[first.clone(), first.clone()], key).is_err());
        assert!(resolve(&[second], key).is_err());
        assert!(prepare(&mut first).is_err());
    }

    #[test]
    fn observation_only_units_cannot_claim_a_native_binding() {
        let mut value = sample();
        value["units"][0]["binding"] =
            json!({"server":"s","session":"a","thread":"t","stop":"state@1"});
        assert!(prepare(&mut value.clone()).is_ok());
        value["stop_scope"] = json!("none");
        assert!(prepare(&mut value).is_err());
    }

    #[test]
    fn malformed_units_links_and_stop_claims_are_rejected() {
        let mut value = sample();
        let mut other = value["units"][0].clone();
        value["units"].as_array_mut().unwrap().push(other.clone());
        assert!(prepare(&mut value.clone()).is_err());
        other["id"] = json!("b");
        value["units"][1] = other;
        value["links"] = json!([{"from":"a","to":"missing","kind":"wait"}]);
        assert!(prepare(&mut value.clone()).is_err());
        value["links"][0]["to"] = json!("b");
        assert!(prepare(&mut value.clone()).is_ok());
        for unit in value["units"].as_array_mut().unwrap() {
            unit["binding"] = json!({"server":"s","session":"a","thread":"t","stop":"r"});
        }
        assert!(prepare(&mut value).is_err());
    }

    #[test]
    fn a_missing_local_is_distinct_from_an_empty_value() {
        let validator = jsonschema::draft202012::new(&schema()).unwrap();
        let mut value = sample();
        prepare(&mut value).unwrap();
        value["units"][0]["frames"] = json!([{"function":"f","locals":[{"name":"v","value":""}]}]);
        assert!(validator.is_valid(&value));
        value["units"][0]["frames"][0]["locals"][0]["unavailable"] = json!("optimized");
        assert!(!validator.is_valid(&value));
        value["units"][0]["frames"][0]["locals"][0] = json!({"name":"v","unavailable":"optimized"});
        assert!(validator.is_valid(&value));
        value["stop_scope"] = json!("task");
        assert!(!validator.is_valid(&value));
    }
}
