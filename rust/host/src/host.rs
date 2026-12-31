//! The host itself: what its parts share, and how it starts and stops.
use crate::approvals::reasons::AwaitedReasons;
use crate::channels::Channels;
use crate::cli;
use crate::containers::Containers;
use crate::containers::images::Images;
use crate::db::{Db, migrations};
use crate::delivery::Deliveries;
use crate::docker::Docker;
use crate::gateway::OneCli;
use crate::gateway::approvals::Approvals;
use crate::reconcile::{Limits, Upkeep};
use crate::registration::Registrations;
use crate::session_spec::MountPolicy;
use crate::typing::Typing;
use anyhow::Result;
use jsrt::{date, json};
use nanoclaw_core::config::Config;
use nanoclaw_core::mailbox::SqliteAgentMailbox;
use nanoclaw_core::{id, log};
use std::cell::RefCell;
use std::rc::Rc;
use tokio::sync::watch;
use tokio::task::AbortHandle;

pub struct Host {
    pub config: Config,
    pub db: Db,
    pub mailboxes: SqliteAgentMailbox,
    pub channels: Channels,
    pub docker: Rc<Docker>,
    pub gateway: Rc<OneCli>,
    pub containers: Containers,
    /// This installation, among others on the machine.
    pub install: String,
    /// This run of the host.
    pub instance_id: String,
    pub(crate) started_at: String,
    pub(crate) awaited_reasons: AwaitedReasons,
    pub(crate) registrations: Registrations,
    pub(crate) typing: Typing,
    pub(crate) gateway_approvals: Approvals,
    pub(crate) images: Images,
    pub(crate) deliveries: Deliveries,
    pub(crate) upkeep: Upkeep,
    pub(crate) limits: Limits,
    /// Keeps our lease as a live host.
    pub(crate) lease: RefCell<Option<AbortHandle>>,
    is_ready: watch::Sender<bool>,
}

impl Host {
    pub fn new(config: Config) -> Result<Rc<Self>> {
        let db = Db::open(&config.central_db_path())?;
        migrations::run(&db)?;
        let (root, data) = (config.root().to_path_buf(), config.data_dir());
        let runner = root.join("container/agent-runner");
        let materials = std::env::var_os("NANOCLAW_SESSION_MATERIAL_ROOT").filter(|path| !path.is_empty());
        let policy = MountPolicy {
            groups_root: config.groups_dir(),
            surface_roots: vec![
                runner.join("src"),
                runner.join("bin"),
                root.join("container/skills"),
                root.join("container/CLAUDE.md"),
            ],
            materials_root: materials.map_or_else(|| data.join("session-materials"), |path| root.join(path)),
            gateway_trust_root: data.join("gateway-trust"),
            data_root: data.clone(),
        };
        let install = config.install_slug()?;
        let network = config.egress_lockdown().then(|| config.egress_network());
        Ok(Rc::new(Self {
            mailboxes: SqliteAgentMailbox::new(&data),
            channels: Channels::default(),
            docker: Rc::new(Docker::new(install.clone(), policy, network)),
            gateway: Rc::new(OneCli::new(&config)?),
            containers: Containers::default(),
            instance_id: id::random_uuid(),
            started_at: date::now_iso(),
            awaited_reasons: AwaitedReasons::default(),
            registrations: Registrations::default(),
            typing: Typing::default(),
            gateway_approvals: Approvals::default(),
            images: Images::default(),
            deliveries: Deliveries::default(),
            upkeep: Upkeep::default(),
            limits: Limits::new(&config.absolute_ceiling_ms_raw(), &config.claim_stuck_ms_raw()),
            lease: RefCell::default(),
            is_ready: watch::Sender::new(false),
            install,
            db,
            config,
        }))
    }

    /// Until then, what arrives from the channels waits.
    pub(crate) async fn ready_for_messages(&self) {
        let _ = self.is_ready.subscribe().wait_for(|ready| *ready).await;
    }

    ///
    /// Take messages, for as long as the server is kept.
    pub async fn start(self: &Rc<Self>) -> Result<cli::server::Server> {
        log::info("Central DB ready", json!({"dialect": "sqlite"}));
        self.backfill_container_configs()?;
        self.docker.ensure_running().await?;
        self.docker.remove_leftovers().await;
        self.start_lease()?;
        self.start_channels().await;
        self.start_gateway_approvals().await?;
        self.adopt_containers().await?;
        self.is_ready.send_replace(true);
        self.start_deliveries();
        log::info("Delivery polls started", json!({}));
        self.start_upkeep();
        log::info("Host sweep started", json!({}));
        let server = cli::server::Server::start(self)?;
        log::info("NanoClaw running", json!({}));
        self.refresh_group_images();
        Ok(server)
    }

    ///
    /// Containers stay, for the next host to take over.
    pub async fn stop(&self) {
        self.containers.leave();
        self.stop_gateway_approvals().await;
        self.end_lease();
        self.deliveries.stop();
        self.upkeep.stop();
        self.channels.stop().await;
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::db::agent_groups::AgentGroup;
    use std::ops::Deref;
    use std::path::{Path, PathBuf};

    /// A folder that is gone after the test.
    pub struct Scratch(PathBuf);
    impl Scratch {
        pub fn new() -> Self {
            let folder = std::env::temp_dir().join(format!("nanoclaw-host-test-{}", id::random_uuid()));
            std::fs::create_dir_all(&folder).unwrap();
            Self(folder)
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A host with an installation of its own. Nothing of it runs yet.
    pub struct TestHost {
        host: Rc<Host>,
        _files: Scratch,
    }
    impl Deref for TestHost {
        type Target = Rc<Host>;
        fn deref(&self) -> &Rc<Host> {
            &self.host
        }
    }
    impl TestHost {
        pub fn create_test_group(&self, id: &str) -> AgentGroup {
            let group = AgentGroup {
                id: id.into(),
                name: id.into(),
                folder: id.into(),
                agent_provider: None,
                created_at: jsrt::date::now_iso(),
            };
            self.db.create_agent_group(&group).unwrap();
            self.init_group_files(&group, None, None).unwrap();
            group
        }
    }
    pub fn host() -> TestHost {
        let scratch = Scratch::new();
        TestHost { host: Host::new(Config::at(scratch.path())).unwrap(), _files: scratch }
    }
}
