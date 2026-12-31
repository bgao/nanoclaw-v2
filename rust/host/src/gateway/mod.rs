//! The credential gateway: OneCLI holds the accounts and keys, and agents reach the world through it.
//!
//! Neither this program nor an agent ever sees a secret. An agent group is known to the gateway
//! by its id, and gets the credentials an operator granted it there.
pub mod approvals;
pub mod credentials;
mod files;
pub(crate) mod login_stub;

use crate::session_spec::{Env, GatewayAddress, Mount, MountClass};
use anyhow::{Context, Result, anyhow, bail};
use credentials::Vault;
use jsrt::regex::{self, Regex};
use jsrt::{Value, json};
use nanoclaw_core::config::Config;
use nanoclaw_core::{approval_card, env, log};
use reqwest::{Client, Method, Response, StatusCode};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::time::sleep;
use url::Url;

/// The skill that tells an agent how to work with this gateway.
pub const AGENT_SKILLS: &[&str] = &["onecli-gateway"];
/// Approvals an older version stored under this name are swept with ours.
pub const LEGACY_APPROVAL_ACTION: &str = "onecli_credential";

const DEFAULT_URL: &str = "https://api.onecli.sh";
const COMBINED_CA_TARGET: &str = "/tmp/onecli-combined-ca.pem";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const GRANT_TIMEOUT: Duration = Duration::from_secs(10);
/// The gateway holds a poll open for up to 30 seconds.
const NOT_OURS_PAUSE: Duration = Duration::from_secs(60);
const POLL_TIMEOUT: Duration = Duration::from_secs(35);
const HEALTH_INTERVAL: Duration = Duration::from_secs(5);

/// What the gateway adds to an agent's container.
#[derive(Debug, Default)]
pub struct Contribution {
    pub env: Env,
    pub mounts: Vec<Mount>,
}

/// A request the gateway holds until someone answers.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub id: String,
    pub agent_group_id: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub host: String,
    pub summary: Value,
    pub title: String,
    pub question: String,
    pub audit: Value,
}

/// What an operator does to connect an account.
#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Connection {
    ActionRequired { action: &'static str, connect_url: String, message: &'static str },
    Unsupported { message: &'static str },
}

pub struct OneCli {
    client: Client,
    url: String,
    api_key: Option<String>,
    project: Option<String>,
    approvals_url: RefCell<Option<String>>,
    container: String,
    anthropic_base_url: Option<String>,
    console_url: Option<String>,
    vault: Vault,
    data_dir: PathBuf,
    /// One setup at a time for each agent, so that sessions starting together do not race.
    setups: RefCell<HashMap<(String, String), Setup>>,
    in_flight: RefCell<HashSet<String>>,
    /// Requests of other installations on the same gateway.
    not_ours: RefCell<HashSet<String>>,
    monitoring: Cell<bool>,
}

/// Whoever asks while an agent is set up gets the same answer.
type Setup = Weak<OnceCell<Result<(), String>>>;

impl OneCli {
    pub fn new(config: &Config) -> Result<Self> {
        Self::check_selected(config)?;
        let setting = |key: &str| {
            let set = std::env::var(key).ok().filter(|value| !value.is_empty());
            set.or_else(|| env::env_value(key, config.root()))
        };
        let from_env = |key: &str| std::env::var(key).ok().filter(|value| !value.is_empty());
        // The gateway is on this machine or named by its own address: a proxy for the web is not for it.
        let client = Client::builder().no_proxy().build()?;
        Ok(Self {
            client,
            url: trimmed(&setting("ONECLI_URL").unwrap_or_else(|| DEFAULT_URL.into())),
            api_key: setting("ONECLI_API_KEY"),
            project: from_env("ONECLI_PROJECT_ID"),
            approvals_url: RefCell::new(from_env("ONECLI_GATEWAY_URL")),
            container: setting("ONECLI_GATEWAY_CONTAINER").unwrap_or_else(|| "onecli".into()),
            anthropic_base_url: setting("ANTHROPIC_BASE_URL"),
            console_url: setting("ONECLI_CONSOLE_URL"),
            vault: Vault::new(&config.data_dir()),
            data_dir: config.data_dir(),
            setups: RefCell::default(),
            in_flight: RefCell::default(),
            not_ours: RefCell::default(),
            monitoring: Cell::new(false),
        })
    }

    /// ts: src/gateway-providers/index.ts#{configuredGatewayProviderKind,getGatewayProvider}
    fn check_selected(config: &Config) -> Result<()> {
        const KEY: &str = "NANOCLAW_GATEWAY_PROVIDER";
        let set = std::env::var(KEY).ok().filter(|kind| !kind.trim().is_empty());
        let kind = set.or_else(|| env::env_value(KEY, config.root())).unwrap_or_default().trim().to_lowercase();
        if !kind.is_empty() && kind != "onecli" {
            bail!(
                "NANOCLAW_GATEWAY_PROVIDER='{kind}' but no gateway provider is registered for '{kind}'; \
                 installed: onecli. Other gateways run with the TypeScript host only."
            );
        }
        log::info("Gateway provider selected", json!({"gatewayProvider": "onecli"}));
        Ok(())
    }

    pub fn address(&self) -> GatewayAddress {
        GatewayAddress { endpoint: "host.docker.internal".into(), container: self.container.clone() }
    }

    /// ts: src/gateway-connections.ts#connectGatewayAccount
    pub fn connect(&self, raw_host: &str) -> Result<Connection> {
        let host = raw_host.trim().to_lowercase();
        if host.len() > 253 || !is_host_name(&host) {
            bail!("Supply a hostname only, without URL, port, path, or credentials");
        }
        let Some(console) = &self.console_url else {
            return Ok(Connection::Unsupported {
                message: "Use the native connect_url returned by OneCLI, or ask the operator to set \
                          ONECLI_CONSOLE_URL for a console handoff. Do not guess a dashboard URL from an API URL.",
            });
        };
        let url = Url::parse(console).context("Invalid URL")?;
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        let safe_scheme = url.scheme() == "https" || url.scheme() == "http" && local;
        if !safe_scheme || !url.username().is_empty() || url.password().is_some() || console.len() > 4096 {
            bail!("Gateway returned an unsafe connection URL");
        }
        Ok(Connection::ActionRequired {
            action: "operator_console",
            connect_url: console.clone(),
            message: "Connect the account in OneCLI and grant access to the agent, then retry the original request. \
                      A native connect_url returned by the gateway can be used directly.",
        })
    }

    async fn call(&self, method: Method, url: &str, body: Option<Value>, limit: Duration) -> Result<Response> {
        let mut request = self.client.request(method, url).timeout(limit);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        if let Some(project) = &self.project {
            request = request.header("X-Project-Id", project);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        Ok(request.send().await?)
    }

    /// Know this agent group, give it its model credential, and say what its container needs.
    pub async fn session(
        &self,
        agent_group_id: &str,
        group_name: &str,
        provider: Option<&str>,
    ) -> Result<Contribution> {
        self.ensure_agent(agent_group_id, group_name, provider).await?;
        let agent = encoded(agent_group_id);
        let url = format!("{}/v1/container-config?agent={agent}", self.url);
        let response = self.call(Method::GET, &url, None, CALL_TIMEOUT).await?;
        let config: Value = checked(response, &url)?.json().await?;
        let account = self.login_account(&config).await?;
        let contribution = self.contribution(&config, account.as_deref())?;
        log::info("OneCLI gateway applied", json!({"agentGroupId": agent_group_id}));
        Ok(contribution)
    }

    async fn ensure_agent(&self, id: &str, name: &str, provider: Option<&str>) -> Result<()> {
        let key = (id.to_string(), provider.unwrap_or_default().to_string());
        let running = self.setups.borrow().get(&key).and_then(Weak::upgrade);
        let setup = running.unwrap_or_else(|| {
            let setup = Rc::default();
            self.setups.borrow_mut().insert(key, Rc::downgrade(&setup));
            setup
        });
        let set_up = async || self.set_up_agent(id, name, provider).await.map_err(|error| error.to_string());
        setup.get_or_init(set_up).await.clone().map_err(anyhow::Error::msg)
    }

    async fn set_up_agent(&self, id: &str, name: &str, provider: Option<&str>) -> Result<()> {
        let url = format!("{}/v1/agents", self.url);
        let body = json!({"name": name, "identifier": id});
        let response = self.call(Method::POST, &url, Some(body), CALL_TIMEOUT).await?;
        if response.status() != StatusCode::CONFLICT {
            checked(response, &url)?;
        }
        let Some(provider) = provider else { return Ok(()) };
        let attached = self.grant_provider_credentials(id, provider).await.map_err(|error| {
            let text = format!(
                "OneCLI: could not grant the {provider} model credential to agent group {id} ({error}); \
                 the next spawn retries"
            );
            error.context(text)
        })?;
        if attached > 0 {
            log::info(
                "OneCLI model credential granted",
                json!({"agentGroupId": id, "provider": provider, "secrets": attached}),
            );
        }
        Ok(())
    }

    /// ts: src/gateway-providers/onecli.ts#grantProviderCredentials
    ///
    /// Attach the model credential recorded for this provider to the agent. Returns how many were missing.
    async fn grant_provider_credentials(&self, agent_group_id: &str, provider: &str) -> Result<usize> {
        let get = async |path: &str| -> Result<Response> {
            self.call(Method::GET, &format!("{}{path}", self.url), None, GRANT_TIMEOUT).await
        };
        let list = async |path: &str| -> Result<Vec<Value>> {
            let response = get(path).await?;
            if !response.status().is_success() {
                bail!("GET {path} returned {}", response.status().as_u16());
            }
            let body: Value = response.json().await?;
            let rows = if body.is_array() { &body } else { &body["data"] };
            rows.as_array().cloned().ok_or_else(|| anyhow!("GET {path} did not return a list"))
        };
        let agents = list("/v1/agents").await?;
        let agent = agents.iter().find(|agent| agent["identifier"] == agent_group_id);
        let agent = agent
            .and_then(|agent| agent["id"].as_str())
            .ok_or_else(|| anyhow!("OneCLI agent {agent_group_id} not found"))?;
        let agent_path = format!("/v1/agents/{}", encoded(agent));
        let grants_path = format!("{agent_path}/grants");
        let grants = get(&grants_path).await?;
        let status = grants.status();
        let grants: Value = grants.json().await.unwrap_or_default();
        if status == StatusCode::NOT_FOUND && is_unknown_route(&grants) {
            // An older gateway gives every agent every credential.
            return Ok(0);
        }
        if !status.is_success() {
            bail!("GET {grants_path} returned {}", status.as_u16());
        }
        let Some(granted) = grants["secrets"].as_array() else {
            bail!("GET {grants_path} did not return a secrets list");
        };
        let held: HashSet<&str> = granted.iter().filter_map(|grant| grant["secretId"].as_str()).collect();
        let secrets = list("/v1/secrets").await?;
        let record = self.vault.for_provider(provider, &secrets, agent_group_id).await?;
        let live = |id: &&String| secrets.iter().any(|secret| secret["id"] == **id);
        let ids: Vec<&String> = record.providers.get(provider).into_iter().flatten().filter(live).collect();
        let mut attached = 0;
        for id in ids.iter().filter(|id| !held.contains(id.as_str())) {
            let url = format!("{}{agent_path}/grants/secrets/{}", self.url, encoded(id));
            let status = self.call(Method::PUT, &url, None, GRANT_TIMEOUT).await?.status();
            if !status.is_success() {
                bail!("attaching secret {id} returned {}", status.as_u16());
            }
            attached += 1;
        }
        if ids.is_empty() {
            let unrecorded = credentials::unrecorded_model_keys(&record, provider, &secrets);
            if unrecorded.is_empty() {
                log::warn(
                    "No model credential recorded for this provider is in the OneCLI vault; \
                     the group gets none until its login is run again",
                    json!({"agentGroupId": agent_group_id, "provider": provider}),
                );
            } else {
                let names: Vec<&str> = unrecorded.iter().map(|(_, name)| &**name).collect();
                let already_held = unrecorded.iter().any(|(id, _)| held.contains(&**id));
                let tell = if already_held { log::warn } else { log::error };
                tell(
                    &format!(
                        "OneCLI holds a {provider} model key NanoClaw never recorded, so new groups get no key: \
                         run `pnpm exec tsx setup/index.ts --step gateway-auth {provider}` to sign in and record one"
                    ),
                    json!({"agentGroupId": agent_group_id, "provider": provider, "unrecorded": names}),
                );
            }
        }
        Ok(attached)
    }

    /// ts: src/gateway-providers/onecli.ts#stubAccountId
    ///
    /// The account a ChatGPT login stands for, if the container gets such a login and needs to know.
    async fn login_account(&self, config: &Value) -> Result<Option<String>> {
        if !stubs(config).any(|(content, _)| login_stub::needs_account_id(content)) {
            return Ok(None);
        }
        let url = format!("{}/v1/secrets", self.url);
        let response = self.call(Method::GET, &url, None, CALL_TIMEOUT).await?;
        let status = response.status();
        if status.is_server_error() {
            bail!("OneCLI secret metadata unavailable: status {}", status.as_u16());
        }
        if !status.is_success() {
            log::warn(
                "OneCLI secret metadata refused; login stand-in keeps its placeholder account id",
                json!({"status": status.as_u16()}),
            );
            return Ok(None);
        }
        let (account, logins) = login_stub::stored_account_id(&response.json().await?);
        if account.is_none() {
            log::warn(
                "OneCLI login stand-in keeps its placeholder account id",
                json!({
                    "storedLogins": logins,
                    "hint": "keep one ChatGPT login in OneCLI (onecli secrets list / delete), then sign in again",
                }),
            );
        }
        Ok(account)
    }

    /// ts: src/gateway-providers/onecli.ts#{contributionFromConfig,withProviderEnv}
    pub fn contribution(&self, config: &Value, account: Option<&str>) -> Result<Contribution> {
        let text = |key: &str| config[key].as_str().ok_or_else(|| anyhow!("OneCLI container config has no {key}"));
        let variables = config["env"].as_object().into_iter().flatten();
        let mut env: Env =
            variables.filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string()))).collect();
        let mut mounts = Vec::new();
        let mut mount = |kind, content: &str, target: &str| -> Result<()> {
            mounts.push(Mount {
                class: MountClass::AllowlistedExtra,
                host_path: files::stage(&self.data_dir, kind, content)?,
                container_path: target.into(),
                read_only: true,
            });
            Ok(())
        };
        let certificate = text("caCertificate")?;
        mount(files::Kind::Certificate, certificate, text("caCertificateContainerPath")?)?;
        if let Some(bundle) = files::combined_ca_bundle(certificate)? {
            mount(files::Kind::Bundle, &bundle, COMBINED_CA_TARGET)?;
            env.insert("SSL_CERT_FILE".into(), COMBINED_CA_TARGET.into());
            env.insert("DENO_CERT".into(), COMBINED_CA_TARGET.into());
        }
        for (content, target) in stubs(config) {
            let content = login_stub::without_plan_claim(content);
            let content = account.map_or(content.clone(), |id| login_stub::with_account_id(&content, id));
            mount(files::Kind::Stub, &content, target)?;
        }
        if let Some(url) = &self.anthropic_base_url {
            env.insert("ANTHROPIC_BASE_URL".into(), url.clone());
            env.insert("ANTHROPIC_AUTH_TOKEN".into(), "gateway-managed".into());
        }
        Ok(Contribution { env, mounts })
    }

    /// Ask the gateway how it is while sessions depend on it. Returns once it does not answer well.
    pub async fn watch_health(self: &Rc<Self>, in_use: impl Fn() -> bool) -> Option<String> {
        if self.monitoring.replace(true) {
            return None;
        }
        let url = format!("{}/v1/health", self.url);
        let failed = loop {
            sleep(HEALTH_INTERVAL).await;
            if !in_use() {
                break None;
            }
            let error = match self.client.get(&url).timeout(CALL_TIMEOUT).send().await {
                Ok(response) if response.status().is_success() => continue,
                Ok(response) => format!("status {}", response.status().as_u16()),
                Err(error) => error.to_string(),
            };
            let reason = "OneCLI gateway unavailable";
            log::error(reason, json!({"err": error}));
            break Some(reason.to_string());
        };
        self.monitoring.set(false);
        failed
    }

    async fn approvals_url(&self) -> Result<String> {
        if let Some(url) = &*self.approvals_url.borrow() {
            return Ok(url.clone());
        }
        let url = format!("{}/v1/gateway-url", self.url);
        let response = self.call(Method::GET, &url, None, CALL_TIMEOUT).await?;
        if !response.status().is_success() {
            bail!("[URL={url}] [StatusCode={}] Failed to resolve gateway URL", response.status().as_u16());
        }
        let body: Value = response.json().await?;
        let found = trimmed(body["url"].as_str().ok_or_else(|| anyhow!("OneCLI named no gateway URL"))?);
        *self.approvals_url.borrow_mut() = Some(found.clone());
        Ok(found)
    }

    /// Poll for held requests, and give each to `decide` once. An error from `decide` leaves the
    /// request held, for the poll to bring again. Runs until dropped, or until it cannot find the gateway.
    pub async fn follow_approvals<F>(self: &Rc<Self>, decide: impl Fn(ApprovalRequest) -> F) -> Result<()>
    where
        F: Future<Output = Result<bool>> + 'static,
    {
        let base = self.approvals_url().await?;
        loop {
            let Ok(requests) = self.poll_approvals(&base).await else {
                sleep(Duration::from_secs(5)).await;
                continue;
            };
            for raw in requests {
                let id = jsrt::json::to_text(&raw["id"]);
                self.in_flight.borrow_mut().insert(id.clone());
                let decision = approval_request(&raw).map(&decide);
                let (gateway, url) = (self.clone(), format!("{base}/v1/approvals/{}/decision", encoded(&id)));
                tokio::task::spawn_local(async move {
                    let answer = match decision {
                        Ok(decision) => decision.await,
                        Err(error) => {
                            log::error(
                                "OneCLI approval translation failed closed",
                                json!({"requestId": id, "err": log::err(&error)}),
                            );
                            Ok(false)
                        }
                    };
                    if let Ok(approved) = answer {
                        let body = json!({"decision": if approved { "approve" } else { "deny" }});
                        let _ = gateway.call(Method::POST, &url, Some(body), CALL_TIMEOUT).await;
                    } else {
                        // Not ours to answer. The gateway goes on naming it, so look away for a while.
                        gateway.in_flight.borrow_mut().remove(&id);
                        gateway.not_ours.borrow_mut().insert(id.clone());
                        sleep(NOT_OURS_PAUSE).await;
                        gateway.not_ours.borrow_mut().remove(&id);
                    }
                    gateway.in_flight.borrow_mut().remove(&id);
                });
            }
        }
    }

    /// Whether a request still waits for its decision, or the gateway for our answer.
    pub fn is_deciding(&self) -> bool {
        !self.in_flight.borrow().is_empty()
    }

    async fn poll_approvals(&self, base: &str) -> Result<Vec<Value>> {
        let mut url = format!("{base}/v1/approvals/pending");
        let known: Vec<String> = self.in_flight.borrow().union(&self.not_ours.borrow()).cloned().collect();
        if !known.is_empty() {
            url = format!("{url}?exclude={}", encoded(&known.join(",")));
        }
        let response = self.call(Method::GET, &url, None, POLL_TIMEOUT).await?;
        let mut body: Value = checked(response, &url)?.json().await?;
        match body["requests"].take() {
            Value::Array(requests) => Ok(requests),
            _ => bail!("Approval poll returned no list"),
        }
    }
}

fn trimmed(url: &str) -> String {
    url.trim_end_matches('/').into()
}

fn encoded(text: &str) -> String {
    let plain = |byte: &u8| byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(byte);
    text.bytes().map(|b| if plain(&b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

fn checked(response: Response, url: &str) -> Result<Response> {
    let status = response.status();
    if !status.is_success() {
        let reason = status.canonical_reason().unwrap_or_default();
        bail!("[URL={url}] [StatusCode={}] OneCLI returned {} {reason}", status.as_u16(), status.as_u16());
    }
    Ok(response)
}

fn is_unknown_route(body: &Value) -> bool {
    let error = &body["error"];
    error["type"] == "invalid_request_error"
        || error["message"].as_str().is_some_and(|text| text.starts_with("Unrecognized request URL"))
}

/// The stand-in login files: their content, and where they go in the container.
fn stubs(config: &Value) -> impl Iterator<Item = (&str, &str)> {
    let list = config["credentialStubs"].as_array().into_iter().flatten();
    list.filter_map(|stub| Some((stub["content"].as_str()?, stub["containerPath"].as_str()?)))
}

pub fn is_host_name(host: &str) -> bool {
    static HOST: LazyLock<Regex> =
        LazyLock::new(|| regex::literal(r"^(?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\.)+[a-z]{2,}$", ""));
    regex::test(&HOST, host)
}

fn approval_request(raw: &Value) -> Result<ApprovalRequest> {
    let text = |value: &Value, name: &str| {
        value.as_str().map(String::from).ok_or_else(|| anyhow!("OneCLI approval has no {name}"))
    };
    let (method, host, path) =
        (text(&raw["method"], "method")?, text(&raw["host"], "host")?, text(&raw["path"], "path")?);
    let agent = text(&raw["agent"]["name"], "agent name")?;
    let shown = json!({"agent": agent, "method": method, "host": host, "path": path});
    Ok(ApprovalRequest {
        id: text(&raw["id"], "id")?,
        agent_group_id: raw["agent"]["externalId"].as_str().unwrap_or_default().into(),
        created_at: text(&raw["createdAt"], "creation time")?,
        expires_at: raw["expiresAt"].as_str().map(String::from),
        summary: approval_card::normalize_gateway_approval_summary(&shown, raw.get("summary")),
        title: "Credentials Request".into(),
        question: question(&agent, &method, &host, &path, &raw["summary"]),
        audit: json!({"method": method, "host": host, "path": path}),
        host,
    })
}

/// Requests hold text an agent wrote. It must not become markup on the card.
fn plain(text: &str) -> String {
    let kept = text.chars().filter(|c| !matches!(c, '\0' | '\r'));
    kept.map(|c| if "<>&`*_~[]()".contains(c) { '_' } else { c }).collect()
}

fn question(agent: &str, method: &str, host: &str, path: &str, summary: &Value) -> String {
    let mut lines = vec![format!("*Agent:* `{}`", plain(agent))];
    let details = summary["details"].as_array().filter(|details| !details.is_empty());
    if let Some(details) = details {
        if let Some(action) = summary["action"].as_str().filter(|action| !action.is_empty()) {
            lines.push(format!("*Action:* `{}`", plain(action)));
        }
        let mut budget = 2_200;
        for detail in details {
            if budget <= 0 {
                break;
            }
            let value = &detail["value"];
            let raw = plain(&value.as_str().map_or_else(|| jsrt::json::stringify(value), String::from));
            let shown = jsrt::string::slice(&raw, 0, Some(budget.min(900)));
            let label = jsrt::json::to_text(&detail["label"]);
            lines.push(if shown.contains('\n') {
                format!("*{}:*\n```\n{shown}\n```", plain(&label))
            } else {
                format!("*{}:* `{shown}`", plain(&label))
            });
            budget -= (jsrt::string::len(&shown) + jsrt::string::len(&label) + 8) as i64;
        }
    } else {
        let bare = path.split(['?', '#']).next().unwrap_or_default();
        lines.push(format!("`{}`", plain(&format!("{method} {host}{bare}"))));
    }
    jsrt::string::slice(&lines.join("\n"), 0, Some(2_600))
}
