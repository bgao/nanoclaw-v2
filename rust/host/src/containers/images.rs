//! A group's own image, with the packages it asked for on top of everyone's.
use crate::db::container_configs::ScalarColumn;
use crate::docker;
use crate::host::Host;
use anyhow::{Context, Result, bail};
use jsrt::json;
use nanoclaw_core::log;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::spawn_local;

const BASE_LABEL: &str = "dev.nanoclaw.derived-from";

#[derive(Default)]
pub struct Images {
    /// One build at a time for each group.
    turns: RefCell<HashMap<String, Rc<Mutex<()>>>>,
    queued: RefCell<HashSet<String>>,
    /// The base image that a group's rebuild failed on, so as not to try it for every message.
    failed: RefCell<HashMap<String, String>>,
}

async fn inspect(image: &str, format: &str) -> Option<String> {
    let args = ["image", "inspect", "--format", format, image];
    docker::run(&args, Duration::from_secs(30)).await.ok().map(|out| out.trim().to_string())
}

fn dockerfile(image: &str, base_id: Option<&str>, apt: &[String], npm: &[String]) -> String {
    let mut lines = format!("FROM {image}\nUSER root\n");
    if !apt.is_empty() {
        let packages = apt.join(" ");
        lines += &format!("RUN apt-get update && apt-get install -y {packages} && rm -rf /var/lib/apt/lists/*\n");
    }
    if !npm.is_empty() {
        let allow = |name: &String| format!("echo 'only-built-dependencies[]={name}' >> /root/.npmrc");
        let allow: Vec<String> = npm.iter().map(allow).collect();
        lines += &format!("RUN {} && pnpm install -g {}\n", allow.join(" && "), npm.join(" "));
    }
    lines += "USER node\nLABEL dev.nanoclaw.image-source=\"derived\"\n";
    if let Some(id) = base_id {
        lines += &format!("LABEL {BASE_LABEL}=\"{id}\"\n");
    }
    lines
}

impl Host {
    fn build_turn(&self, agent_group_id: &str) -> Rc<Mutex<()>> {
        self.images.turns.borrow_mut().entry(agent_group_id.into()).or_default().clone()
    }

    /// ts: src/container-runner.ts#buildAgentGroupImage
    pub async fn build_group_image(&self, agent_group_id: &str) -> Result<()> {
        let turn = self.build_turn(agent_group_id);
        let _turn = turn.lock().await;
        let tag = self.build_image(agent_group_id).await?;
        self.db.set_container_config(agent_group_id, &[(ScalarColumn::ImageTag, &tag)])
    }

    async fn build_image(&self, agent_group_id: &str) -> Result<String> {
        let group = self.db.agent_group(agent_group_id)?.context("Agent group not found")?;
        let config = self.db.container_config(&group.id)?.context("Container config not found")?;
        let apt: Vec<String> = serde_json::from_str(&config.packages_apt)?;
        let npm: Vec<String> = serde_json::from_str(&config.packages_npm)?;
        if apt.is_empty() && npm.is_empty() {
            bail!("No packages to install. Use install_packages first.");
        }
        let base = self.config.container_image()?;
        let base_id = inspect(&base, "{{.Id}}").await.filter(|id| !id.is_empty());
        let tag = format!("{}:{agent_group_id}", self.config.container_image_base()?);
        let fields = json!({"agentGroupId": agent_group_id, "imageTag": tag, "apt": apt, "npm": npm});
        log::info("Building per-agent-group image", fields);
        let folder = self.config.data_dir();
        let file = folder.join(format!("Dockerfile.{agent_group_id}"));
        std::fs::write(&file, dockerfile(&base, base_id.as_deref(), &apt, &npm))?;
        let path = file.to_string_lossy();
        let built = docker::run_in(&folder, &["build", "-t", &tag, "-f", &path, "."], Duration::from_secs(900)).await;
        std::fs::remove_file(&file)?;
        built?;
        log::info("Per-agent-group image built", json!({"agentGroupId": agent_group_id, "imageTag": tag}));
        Ok(tag)
    }

    /// ts: src/container-runner.ts#refreshStaleGroupImage
    ///
    /// Build a group's image again, in the background, if everyone's image has changed since.
    pub fn refresh_group_image(self: &Rc<Self>, agent_group_id: &str, image_tag: Option<&str>) {
        let derived = self.config.container_image_base().map(|base| format!("{base}:{agent_group_id}")).ok();
        if image_tag.is_none() || image_tag != derived.as_deref() {
            return;
        }
        if !self.images.queued.borrow_mut().insert(agent_group_id.into()) {
            return;
        }
        let (host, id, tag) = (self.clone(), agent_group_id.to_string(), derived.unwrap_or_default());
        spawn_local(async move {
            if let Err(error) = host.refresh_image(&id, &tag).await {
                let what =
                    "Could not rebuild the group image on the current agent image; the group keeps its old image";
                let fix = format!("ncl groups restart --id {id} --rebuild");
                log::warn(what, json!({"agentGroupId": id, "fix": fix, "err": log::err(&error)}));
            }
        });
    }

    async fn refresh_image(&self, agent_group_id: &str, tag: &str) -> Result<()> {
        let turn = self.build_turn(agent_group_id);
        let _turn = turn.lock().await;
        self.images.queued.borrow_mut().remove(agent_group_id);
        let config = self.db.container_config(agent_group_id)?;
        let has_packages = config.is_some_and(|config| {
            config.image_tag.as_deref() == Some(tag) && (config.packages_apt != "[]" || config.packages_npm != "[]")
        });
        if !has_packages {
            return Ok(());
        }
        let Some(base_id) = inspect(&self.config.container_image()?, "{{.Id}}").await.filter(|id| !id.is_empty())
        else {
            return Ok(());
        };
        let built_on = inspect(tag, &format!("{{{{index .Config.Labels \"{BASE_LABEL}\"}}}}")).await;
        let has_failed = self.images.failed.borrow().get(agent_group_id) == Some(&base_id);
        if built_on.as_ref() == Some(&base_id) || has_failed {
            return Ok(());
        }
        let fields = json!({"agentGroupId": agent_group_id, "imageTag": tag, "builtOn": built_on, "baseId": base_id});
        log::info("Group image was built on an older agent image, rebuilding it", fields);
        let built = self.build_image(agent_group_id).await;
        let mut failed = self.images.failed.borrow_mut();
        match &built {
            Ok(_) => failed.remove(agent_group_id),
            Err(_) => failed.insert(agent_group_id.into(), base_id),
        };
        built.map(drop)
    }

    /// ts: src/container-runner.ts#refreshStaleGroupImages
    pub fn refresh_group_images(self: &Rc<Self>) {
        match self.db.container_configs() {
            Ok(configs) => {
                for config in configs {
                    self.refresh_group_image(&config.agent_group_id, config.image_tag.as_deref());
                }
            }
            Err(error) => log::warn("Could not list group images to check", json!({"err": log::err(&error)})),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/container-runner.ts#buildAgentGroupImage
    #[test]
    fn a_dockerfile_adds_the_packages() {
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            dockerfile("base:1", Some("sha256:1"), &names(&["jq", "curl"]), &names(&["a", "@b/c"])),
            "FROM base:1\nUSER root\n\
             RUN apt-get update && apt-get install -y jq curl && rm -rf /var/lib/apt/lists/*\n\
             RUN echo 'only-built-dependencies[]=a' >> /root/.npmrc && \
             echo 'only-built-dependencies[]=@b/c' >> /root/.npmrc && pnpm install -g a @b/c\n\
             USER node\nLABEL dev.nanoclaw.image-source=\"derived\"\nLABEL dev.nanoclaw.derived-from=\"sha256:1\"\n"
        );
    }
}
