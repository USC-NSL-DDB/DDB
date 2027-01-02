//! Installed plugins adapt to the same registry and operation store as linked
//! providers. Only the host can mint a callback for an admitted operation.
mod artifact;
mod duplex;
mod source;
mod subscription;
pub(crate) use source::{Attachment, Role, Source, Sources};

fn isolated(path: &std::path::Path, dir: &std::path::Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(path);
    command
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8");
    command
}

fn default_roles() -> BTreeSet<Role> {
    BTreeSet::from([Role::Actions])
}

#[cfg(test)]
mod tests;
mod wire;

pub(crate) use artifact::install;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::PathBuf,
    sync::Arc,
};

use anyhow::{ensure, Result};
use async_trait::async_trait;
use ddb_api_extension::{
    ExtensionInvocation, ExtensionProvider, ExtensionSchema, InvocationServices, ProviderError,
    ProviderErrorKind, MAX_ACTIONS, MAX_EXTENSIONS,
};
use ddb_api_types::v2::{
    extension_payload::Payload, ExtensionActionDescriptor, ExtensionDescriptor, ExtensionPayload,
    PermissionScope,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{observe::runtime, shutdown::ShutdownCtrl};
use duplex::Connection;
use tokio::sync::watch;

fn default_protocol() -> u32 {
    1
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Service {
    ListFrames,
    ReadFields,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct FieldSet {
    function: String,
    fields: BTreeMap<String, Vec<String>>,
}

/// The operator pins both executable bytes and the maximum callback set.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Package {
    id: String,
    path: PathBuf,
    #[serde(default = "default_protocol")]
    protocol: u32,
    #[serde(default)]
    execution_tags: BTreeSet<String>,
    #[serde(default)]
    read_inspections: BTreeMap<String, BTreeSet<String>>,
    sha256: String,
    #[serde(default = "default_roles")]
    roles: BTreeSet<Role>,
    #[serde(default)]
    pub attach: Option<Attachment>,
    #[serde(default)]
    settings: BTreeMap<String, String>,
    #[serde(default)]
    services: BTreeSet<Service>,
    #[serde(default)]
    field_sets: BTreeMap<String, FieldSet>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    epoch: String,
    id: String,
    release: String,
    providers: Vec<ProviderSpec>,
    #[serde(default)]
    subscriptions: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderSpec {
    id: String,
    title: String,
    description: String,
    state_schema: Value,
    state: Value,
    actions: Vec<ActionSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionSpec {
    id: String,
    #[serde(default)]
    read_only: bool,
    title: String,
    services: BTreeSet<Service>,
    request: Value,
    response: Value,
}

pub(crate) struct Loaded {
    pub providers: Vec<Arc<dyn ExtensionProvider>>,
    pub subscriptions: subscription::Subscriptions,
}

pub(crate) async fn load(
    packages: &[Package],
    shutdown: &ShutdownCtrl,
    model: &Arc<crate::state::RuntimeModel>,
) -> Result<Loaded> {
    ensure!(packages.len() <= 16, "too many installed plugins");
    let mut subscriptions = subscription::Subscriptions::default();
    let mut names = BTreeSet::new();
    let mut providers: Vec<Arc<dyn ExtensionProvider>> = Vec::new();
    for package in packages {
        let field_sets = package
            .field_sets
            .iter()
            .map(|(name, set)| {
                ensure!(
                    !name.is_empty() && name.len() <= 64,
                    "invalid field set name"
                );
                Ok((
                    name.clone(),
                    ddb_api_extension::FrameFields::new(set.function.clone(), set.fields.clone())?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        ensure!(
            field_sets.len() <= 16
                && if package.services.contains(&Service::ReadFields) {
                    package.protocol == 2 && !field_sets.is_empty()
                } else {
                    field_sets.is_empty()
                },
            "read_fields requires protocol 2 and explicit field sets"
        );
        ensure!(package.path.is_absolute(), "plugin path must be absolute");
        ensure!(names.insert(&package.id), "duplicate plugin package");
        ensure!(
            matches!(package.protocol, 1 | 2),
            "unsupported plugin protocol"
        );
        ensure!(
            package.protocol == 1 || package.roles.contains(&Role::Actions),
            "v2 requires the actions role"
        );
        ensure!(
            package.execution_tags.is_empty()
                || (package.protocol == 2
                    && package
                        .execution_tags
                        .iter()
                        .all(|tag| !tag.trim().is_empty())
                    && (!package.execution_tags.contains("*")
                        || package.execution_tags.len() == 1)),
            "expected v2 session tags or a single wildcard"
        );
        ensure!(
            package.protocol == 2 || package.read_inspections.is_empty(),
            "read inspections require protocol v2"
        );
        if !package.roles.contains(&Role::Actions) {
            continue;
        }
        let (peer, registration) = wire::Peer::open(package, shutdown.subscribe()).await?;
        let (connection, mut router) =
            Connection::channel(&peer, package.protocol == 2, field_sets);
        ensure!(
            !registration.providers.is_empty()
                && providers.len() + registration.providers.len() <= MAX_EXTENSIONS,
            "invalid installed provider count"
        );
        for (id, actions) in &package.read_inspections {
            let spec = registration.providers.iter().find(|spec| &spec.id == id);
            ensure!(
                !actions.is_empty()
                    && spec.is_some_and(|spec| actions.iter().all(|id| spec
                        .actions
                        .iter()
                        .any(|action| &action.id == id && action.read_only))),
                "unrecognized read-only inspection"
            );
        }
        for spec in registration.providers {
            let (provider, sink) =
                InstalledProvider::new(connection.clone(), package, &registration.release, spec)?;
            router
                .sinks
                .insert(provider.descriptor.extension_id.clone(), sink);
            providers.push(Arc::new(provider));
        }
        let updates = registration
            .subscriptions
            .contains("execution")
            .then(|| subscriptions.register(package.execution_tags.clone()));
        router.start(peer, Arc::downgrade(model), updates);
    }
    Ok(Loaded {
        providers,
        subscriptions,
    })
}

struct Action {
    services: BTreeSet<Service>,
    request: jsonschema::Validator,
    response: jsonschema::Validator,
    response_uri: String,
}

struct InstalledProvider {
    descriptor: ExtensionDescriptor,
    schemas: Vec<ExtensionSchema>,
    state: watch::Receiver<ExtensionPayload>,
    actions: BTreeMap<String, Action>,
    connection: Arc<Connection>,
}

impl fmt::Debug for InstalledProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("InstalledProvider")
            .field(&self.descriptor.extension_id)
            .finish()
    }
}

fn schema(uri: String, value: &Value) -> Result<ExtensionSchema> {
    ensure!(value.is_object(), "plugin schemas must be JSON objects");
    Ok(ExtensionSchema {
        uri,
        media_type: "application/schema+json".into(),
        content: serde_json::to_vec(value)?,
    })
}

fn validator(value: &Value) -> Result<jsonschema::Validator> {
    // Registration is self-contained. Do not resolve plugin-supplied references.
    fn local(value: &Value) -> bool {
        match value {
            Value::Object(o) => o.iter().all(|(k, v)| {
                !matches!(k.as_str(), "$ref" | "$dynamicRef" | "$recursiveRef") && local(v)
            }),
            Value::Array(a) => a.iter().all(local),
            _ => true,
        }
    }
    ensure!(local(value), "plugin schema references are unsupported");
    jsonschema::draft202012::new(value).map_err(|_| anyhow::anyhow!("invalid plugin schema"))
}

fn payload(descriptor: &ExtensionDescriptor, uri: &str, value: &Value) -> ExtensionPayload {
    ExtensionPayload {
        extension_id: descriptor.extension_id.clone(),
        schema_version: descriptor.version.clone(),
        schema_uri: uri.to_owned(),
        media_type: "application/json".into(),
        payload: Some(Payload::PayloadJson(value.to_string())),
    }
}

impl InstalledProvider {
    fn new(
        connection: Arc<Connection>,
        package: &Package,
        release: &str,
        mut spec: ProviderSpec,
    ) -> Result<(Self, StateSink)> {
        ensure!(
            spec.id.starts_with(&format!("{}.", package.id)),
            "provider outside plugin namespace"
        );
        ensure!(spec.actions.len() <= MAX_ACTIONS, "too many plugin actions");
        let runtime = spec.state_schema.get("x-ddb-runtime").is_some();
        let state_uri = if runtime {
            ensure!(
                package.protocol == 2 && spec.state_schema["x-ddb-runtime"] == 1,
                "unsupported runtime protocol"
            );
            crate::observe::provider::validate_name(&spec.id)?;
            spec.state_schema = runtime::schema();
            runtime::prepare(&mut spec.state)?;
            runtime::uri(&spec.id)
        } else {
            format!("urn:ddb:{}:state", spec.id)
        };
        let root = schema(state_uri, &spec.state_schema)?;
        let contract = validator(&spec.state_schema)?;
        ensure!(
            contract.is_valid(&spec.state),
            "plugin state violates schema"
        );
        let mut descriptor = ExtensionDescriptor {
            extension_id: spec.id,
            owner: package.id.clone(),
            version: release.to_owned(),
            title: spec.title,
            description: spec.description,
            schema_uri: root.uri.clone(),
            schema_hash: format!("{:x}", Sha256::digest(&root.content)),
            required_scopes: vec![PermissionScope::Read as i32],
            minimum_api_version: Some("v2".into()),
            ..Default::default()
        };
        let state = payload(&descriptor, &root.uri, &spec.state);
        let mut schemas = vec![root];
        let mut actions = BTreeMap::new();
        for action in spec.actions {
            ensure!(
                action.services.is_subset(&package.services),
                "ungranted plugin service"
            );
            let prefix = format!("urn:ddb:{}:{}", descriptor.extension_id, action.id);
            let request = schema(format!("{prefix}:request"), &action.request)?;
            let response = schema(format!("{prefix}:response"), &action.response)?;
            let inspection = !action.services.is_empty();
            ensure!(
                !action.read_only || (package.protocol == 2 && inspection),
                "read-only actions require a protocol 2 inspection service"
            );
            let read = action.read_only
                && package
                    .read_inspections
                    .get(&descriptor.extension_id)
                    .is_some_and(|actions| actions.contains(&action.id));
            descriptor.actions.push(ExtensionActionDescriptor {
                id: action.id.clone(),
                title: action.title,
                description: inspection
                    .then(|| "Requires an exact stopped-thread target and stop key.".into()),
                required_scope: if read {
                    PermissionScope::Read
                } else {
                    PermissionScope::Control
                } as i32,
                request_schema_uri: request.uri.clone(),
                response_schema_uri: response.uri.clone(),
                idempotent: false,
            });
            let contract = Action {
                services: action.services,
                request: validator(&action.request)?,
                response: validator(&action.response)?,
                response_uri: response.uri.clone(),
            };
            ensure!(
                actions.insert(action.id, contract).is_none(),
                "duplicate plugin action"
            );
            schemas.extend([request, response]);
        }
        let (sender, state) = watch::channel(state);
        Ok((
            Self {
                descriptor,
                schemas,
                state,
                actions,
                connection,
            },
            StateSink {
                runtime,
                contract,
                sender,
                seq: 0,
            },
        ))
    }
}

struct StateSink {
    runtime: bool,
    contract: jsonschema::Validator,
    sender: watch::Sender<ExtensionPayload>,
    seq: u64,
}

impl StateSink {
    fn publish(&mut self, seq: u64, mut value: Value) -> Result<bool> {
        ensure!(
            self.seq.checked_add(1) == Some(seq),
            "out of sequence publication"
        );
        if self.runtime {
            runtime::prepare(&mut value)?;
        }
        ensure!(self.contract.is_valid(&value), "invalid plugin state");
        self.seq = seq;
        let next = Some(Payload::PayloadJson(value.to_string()));
        Ok(self.sender.send_if_modified(|current| {
            if current.payload == next {
                return false;
            }
            current.payload = next;
            true
        }))
    }
}

struct NoCallbacks;

#[async_trait]
impl InvocationServices for NoCallbacks {
    async fn list_frames(&self, _: u32) -> Result<Value, ProviderError> {
        Err(ProviderError::unsupported())
    }
}

#[async_trait]
impl ExtensionProvider for InstalledProvider {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }
    fn schemas(&self) -> Vec<ExtensionSchema> {
        self.schemas.clone()
    }

    fn state(&self) -> Result<Vec<ExtensionPayload>, ProviderError> {
        if !self.connection.available() {
            return Err(ProviderError::new(
                ProviderErrorKind::Unavailable,
                "plugin disconnected",
            ));
        }
        Ok(vec![self.state.borrow().clone()])
    }

    fn supports_cancellation(&self) -> bool {
        self.connection.supports_cancellation()
    }

    fn requires_stopped_thread(&self, action_id: &str) -> bool {
        self.actions
            .get(action_id)
            .is_some_and(|a| !a.services.is_empty())
    }

    async fn invoke(
        &self,
        invocation: ExtensionInvocation,
    ) -> Result<ExtensionPayload, ProviderError> {
        self.invoke_with_services(invocation, &NoCallbacks).await
    }

    async fn invoke_with_services(
        &self,
        invocation: ExtensionInvocation,
        services: &dyn InvocationServices,
    ) -> Result<ExtensionPayload, ProviderError> {
        let invalid =
            || ProviderError::new(ProviderErrorKind::InvalidRequest, "invalid plugin request");
        let action = self
            .actions
            .get(&invocation.action_id)
            .ok_or_else(invalid)?;
        let Some(Payload::PayloadJson(text)) = invocation.payload.payload else {
            return Err(invalid());
        };
        if text.len() > 48 * 1024 {
            return Err(invalid());
        }
        let input = serde_json::from_str(&text)
            .ok()
            .filter(|v| action.request.is_valid(v))
            .ok_or_else(invalid)?;
        let value = self
            .connection
            .invoke(
                &self.descriptor.extension_id,
                &invocation.action_id,
                input,
                &action.services,
                services,
            )
            .await?;
        if !action.response.is_valid(&value) {
            return Err(ProviderError::new(
                ProviderErrorKind::Failed,
                "invalid plugin response",
            ));
        }
        Ok(payload(&self.descriptor, &action.response_uri, &value))
    }
}
