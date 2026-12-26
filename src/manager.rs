use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use sysinfo::System;

use crate::{
    backend::BackendSet,
    config::{ConfigPaths, HostConfig, InvalidService, expand_path},
    deploy::DeployCoordinator,
    deploy_audit::{HandRolledDeployer, find_hand_rolled_deployers},
    dns::{DnsReconciler, DnsStatus},
    model::{DeploymentRecord, Event, JobRun, RuntimeState, Service, ServiceStatus, ServiceType},
    plugin::{PluginApplication, PluginResolution, application_directory, stdlib_catalog},
    runner::{SharedRunner, SystemRunner},
    state::{PersistentState, ServiceState, StateStore},
};

pub struct Manager {
    pub paths: ConfigPaths,
    runner: SharedRunner,
    backends: BackendSet,
    state: Arc<StateStore>,
    deployer: DeployCoordinator,
    dns: DnsReconciler,
    system: Mutex<System>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyResult {
    pub changed: Vec<String>,
    pub unchanged: Vec<String>,
    pub errors: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyPlan {
    pub services: Vec<String>,
    /// Services that apply will skip, with the reason each is invalid.
    pub invalid: BTreeMap<String, String>,
    pub plugins: Vec<PluginResolution>,
    pub actions: Vec<String>,
    pub note: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub healthy: bool,
    pub version: String,
    pub os: String,
    pub hostname: String,
    pub config: String,
    pub resources: HostResources,
    pub checks: Vec<DoctorCheck>,
    /// Setup smells that do not make the host unhealthy.
    pub advisories: Vec<String>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostResources {
    pub cpu_percent: f64,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub gpu_percent: Option<f64>,
    pub gpu_memory_bytes: Option<u64>,
}
#[derive(Debug, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

impl Manager {
    pub fn system(paths: ConfigPaths) -> Result<Self> {
        Self::new(paths, Arc::new(SystemRunner))
    }
    pub fn new(paths: ConfigPaths, runner: SharedRunner) -> Result<Self> {
        paths.ensure_runtime_dirs()?;
        let state = Arc::new(StateStore::load(&paths)?);
        Ok(Self {
            backends: BackendSet::new(runner.clone(), paths.clone()),
            deployer: DeployCoordinator::new(runner.clone(), state.clone(), paths.clone()),
            dns: DnsReconciler::new(state.clone()),
            system: Mutex::new(System::new_all()),
            paths,
            runner,
            state,
        })
    }
    pub fn config(&self) -> Result<HostConfig> {
        HostConfig::load(&self.paths)
    }
    fn service(&self, name: &str) -> Result<Service> {
        let mut config = self.config()?;
        if let Some(service) = config.services.remove(name) {
            return Ok(service);
        }
        if let Some(invalid) = config.invalid_services.get(name) {
            bail!(
                "{}; fix or remove this service's registry entry, then retry",
                invalid.reason
            );
        }
        bail!("unknown service {name:?}; run `vanityctl list`")
    }

    pub async fn statuses(&self) -> Result<Vec<ServiceStatus>> {
        let config = self.config()?;
        let snapshot = self.state.snapshot();
        let mut statuses = Vec::new();
        for (name, service) in &config.services {
            statuses.push(self.status_for(name, service, &snapshot).await);
        }
        statuses.extend(
            config
                .invalid_services
                .iter()
                .map(|(name, invalid)| invalid_status(name, invalid)),
        );
        statuses.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(statuses)
    }

    async fn status_for(
        &self,
        name: &str,
        service: &Service,
        snapshot: &PersistentState,
    ) -> ServiceStatus {
        let mut effective = service.clone();
        if let Some(value) = snapshot.services.get(name).and_then(|s| s.enabled_override) {
            effective.enabled = value;
        }
        let mut status = self
            .backends
            .get(&service.kind)
            .status(name, &effective)
            .await
            .unwrap_or_else(|error| {
                let mut value = ServiceStatus {
                    name: name.to_owned(),
                    kind: service.kind.clone(),
                    state: RuntimeState::Unknown,
                    health: None,
                    uptime_seconds: None,
                    cpu_percent: None,
                    memory_bytes: None,
                    pid: None,
                    ports: service.ports.clone(),
                    details: Some(error.to_string()),
                    deployment: None,
                    latest_job: None,
                };
                value.health = Some("error".into());
                value
            });
        let state = snapshot.services.get(name);
        if let Some(source) = &service.source {
            let mut deployment = state.map(|s| s.deployment.clone()).unwrap_or_default();
            deployment.auto = auto_deploys(service, state);
            deployment.branch = source.branch.clone();
            status.deployment = Some(deployment);
        }
        status.latest_job = state.and_then(|s| s.job_runs.last().cloned());
        status
    }
    pub async fn status(&self, name: &str) -> Result<ServiceStatus> {
        let config = self.config()?;
        if let Some(invalid) = config.invalid_services.get(name) {
            return Ok(invalid_status(name, invalid));
        }
        let service = config
            .services
            .get(name)
            .with_context(|| format!("unknown service {name:?}; run `vanityctl list`"))?;
        Ok(self.status_for(name, service, &self.state.snapshot()).await)
    }

    pub async fn apply(&self) -> Result<ApplyResult> {
        let config = self.config()?;
        let mut result = ApplyResult {
            changed: vec![],
            unchanged: vec![],
            errors: BTreeMap::new(),
        };
        for (name, invalid) in &config.invalid_services {
            result.errors.insert(name.clone(), invalid.reason.clone());
        }
        let mut unavailable_plugins = BTreeSet::new();
        for (instance, plugin) in &config.resolved_plugins {
            let Some(application) = &plugin.application else {
                continue;
            };
            if let Err(error) = self.materialize_plugin_source(instance, application) {
                result.errors.insert(instance.clone(), format!("{error:#}"));
                unavailable_plugins.insert(instance.clone());
            }
        }
        for (name, service) in &config.services {
            if service
                .generated_by
                .as_ref()
                .is_some_and(|plugin| unavailable_plugins.contains(&plugin.instance))
            {
                continue;
            }
            let outcome = self.ensure_source(service);
            if let Err(error) = outcome {
                result.errors.insert(name.clone(), format!("{error:#}"));
                continue;
            }
            match self.backends.get(&service.kind).apply(name, service).await {
                Ok(true) => result.changed.push(name.clone()),
                Ok(false) => result.unchanged.push(name.clone()),
                Err(error) => {
                    result.errors.insert(name.clone(), format!("{error:#}"));
                }
            }
            self.state
                .update(|s| s.services.entry(name.clone()).or_default().enabled_override = None)?;
            if let Some(source) = &service.source {
                let auto = service
                    .deploy
                    .as_ref()
                    .map(|deploy| deploy.auto)
                    .unwrap_or(false);
                self.state.update(|s| {
                    let state = s.services.entry(name.clone()).or_default();
                    state.auto_deploy_override = None;
                    state.deployment.auto = auto;
                    state.deployment.branch = source.branch.clone();
                })?;
            }
        }
        self.state.event(
            "apply",
            None,
            format!(
                "apply finished: {} changed, {} errors",
                result.changed.len(),
                result.errors.len()
            ),
        )?;
        Ok(result)
    }

    pub fn apply_plan(&self) -> Result<ApplyPlan> {
        let config = self.config()?;
        Ok(ApplyPlan {
            services: config.services.keys().cloned().collect(),
            invalid: config
                .invalid_services
                .iter()
                .map(|(name, invalid)| (name.clone(), invalid.reason.clone()))
                .collect(),
            plugins: config.resolved_plugins.values().cloned().collect(),
            actions: config
                .resolved_plugins
                .iter()
                .filter_map(|(name, plugin)| {
                    plugin.application.as_ref().map(|application| {
                        format!(
                            "materialize {name} from {}@{}",
                            application.repo, application.revision
                        )
                    })
                })
                .chain(
                    config
                        .services
                        .iter()
                        .map(|(name, service)| format!("reconcile {name} ({:?})", service.kind)),
                )
                .collect(),
            note: "dry run only; no service, scheduler, Docker, or launchd changes were made",
        })
    }

    pub fn plugins(&self) -> Result<Vec<PluginResolution>> {
        Ok(self.config()?.resolved_plugins.into_values().collect())
    }

    pub fn plugin(&self, name: &str) -> Result<PluginResolution> {
        self.config()?
            .resolved_plugins
            .remove(name)
            .with_context(|| format!("unknown plugin instance {name:?}"))
    }

    pub fn plugin_library(&self) -> Value {
        json!(stdlib_catalog())
    }

    pub fn materialize_plugin_sources(&self) -> Result<Vec<String>> {
        let config = self.config()?;
        let mut changed = Vec::new();
        for (instance, plugin) in &config.resolved_plugins {
            if let Some(application) = &plugin.application
                && self.materialize_plugin_source(instance, application)?
            {
                changed.push(instance.clone());
            }
        }
        Ok(changed)
    }

    fn materialize_plugin_source(
        &self,
        instance: &str,
        application: &PluginApplication,
    ) -> Result<bool> {
        let target = expand_path(&application.directory)?;
        let marker = self.plugin_source_marker(instance);
        if target.exists() && fs::read_dir(&target)?.next().is_some() {
            let recorded: PluginApplication = serde_json::from_slice(
                &fs::read(&marker).with_context(|| {
                    format!(
                        "plugin {instance}: {} is not empty and has no vanityctl ownership marker; move it aside or choose another directory",
                        target.display()
                    )
                })?,
            )?;
            if recorded.repo != application.repo
                || recorded.revision != application.revision
                || recorded.subdirectory != application.subdirectory
                || recorded.directory != application.directory
            {
                bail!(
                    "plugin {instance}: existing source ownership does not match the requested pinned source; vanityctl will not overwrite it"
                );
            }
            self.verify_plugin_checkout(instance, application, &target)?;
            return Ok(false);
        }

        let parent = target
            .parent()
            .context("plugin application directory has no parent")?;
        fs::create_dir_all(parent)?;
        let temporary = parent.join(format!(
            ".vanityctl-{instance}-clone-{}",
            uuid::Uuid::new_v4()
        ));
        let clone_result = self.runner.run(
            "git",
            &[
                "clone".into(),
                "--no-checkout".into(),
                "--filter=blob:none".into(),
                "--".into(),
                application.repo.clone(),
                temporary.display().to_string(),
            ],
            None,
        );
        if let Err(error) = clone_result {
            remove_temporary(&temporary);
            return Err(error)
                .with_context(|| format!("plugin {instance}: clone application source"));
        }
        let checkout = self.runner.run(
            "git",
            &[
                "checkout".into(),
                "--detach".into(),
                application.revision.clone(),
            ],
            Some(&temporary),
        );
        if let Err(error) = checkout {
            remove_temporary(&temporary);
            return Err(error).with_context(|| {
                format!("plugin {instance}: checkout pinned application revision")
            });
        }
        if let Some(subdirectory) = &application.subdirectory
            && !temporary.join(subdirectory).is_dir()
        {
            remove_temporary(&temporary);
            bail!(
                "plugin {instance}: application subdirectory {subdirectory:?} does not exist at revision {}",
                application.revision
            );
        }
        if let Err(error) = self.verify_plugin_checkout(instance, application, &temporary) {
            remove_temporary(&temporary);
            return Err(error)
                .with_context(|| format!("plugin {instance}: verify cloned application source"));
        }
        let restore_empty_directory = target.exists();
        if restore_empty_directory && let Err(error) = fs::remove_dir(&target) {
            remove_temporary(&temporary);
            return Err(error)
                .with_context(|| format!("plugin {instance}: existing target is no longer empty"));
        }
        if let Err(error) = fs::rename(&temporary, &target) {
            remove_temporary(&temporary);
            if restore_empty_directory {
                let _ = fs::create_dir(&target);
            }
            return Err(error).with_context(|| {
                format!("plugin {instance}: install source at {}", target.display())
            });
        }
        if let Err(error) = write_json_atomically(&marker, application) {
            remove_temporary(&target);
            if restore_empty_directory {
                let _ = fs::create_dir(&target);
            }
            return Err(error).with_context(|| {
                format!("plugin {instance}: record source ownership; cloned source was rolled back")
            });
        }
        Ok(true)
    }

    fn verify_plugin_checkout(
        &self,
        instance: &str,
        application: &PluginApplication,
        directory: &Path,
    ) -> Result<()> {
        let head = self
            .runner
            .run("git", &["rev-parse".into(), "HEAD".into()], Some(directory))?
            .stdout
            .trim()
            .to_string();
        if head != application.revision {
            bail!(
                "plugin {instance}: source checkout is {head}, expected {}",
                application.revision
            );
        }
        let origin = self
            .runner
            .run(
                "git",
                &["remote".into(), "get-url".into(), "origin".into()],
                Some(directory),
            )?
            .stdout
            .trim()
            .to_string();
        if origin != application.repo {
            bail!(
                "plugin {instance}: source origin is {origin:?}, expected {:?}",
                application.repo
            );
        }
        let resolved = application_directory(application);
        let relative = application.subdirectory.as_deref().unwrap_or("");
        let expected = if directory == expand_path(&application.directory)? {
            resolved
        } else {
            directory.join(relative)
        };
        if !expected.is_dir() {
            bail!("plugin {instance}: resolved application directory is missing");
        }
        Ok(())
    }

    fn plugin_source_marker(&self, instance: &str) -> PathBuf {
        self.paths
            .state
            .join("plugin-sources")
            .join(format!("{instance}.json"))
    }

    fn ensure_source(&self, service: &Service) -> Result<()> {
        let Some(source) = &service.source else {
            return Ok(());
        };
        let directory = expand_path(
            service
                .directory
                .as_deref()
                .context("Git-backed service requires directory")?,
        )?;
        if directory.join(".git").exists() {
            return Ok(());
        }
        if directory.exists() && fs::read_dir(&directory)?.next().is_some() {
            bail!("{} exists and is not empty", directory.display());
        }
        if let Some(parent) = directory.parent() {
            fs::create_dir_all(parent)?;
        }
        self.runner.run(
            "git",
            &[
                "clone".into(),
                "--branch".into(),
                source.branch.clone(),
                source.repo.clone(),
                directory.display().to_string(),
            ],
            None,
        )?;
        Ok(())
    }

    pub async fn action(&self, name: &str, action: &str) -> Result<()> {
        let service = self.service(name)?;
        let backend = self.backends.get(&service.kind);
        match action {
            "start" => backend.start(name, &service).await?,
            "stop" => backend.stop(name, &service).await?,
            "restart" => backend.restart(name, &service).await?,
            _ => bail!("unsupported action {action}"),
        }
        self.state
            .event("lifecycle", Some(name), format!("{action} requested"))?;
        Ok(())
    }
    /// Reconcile only this service. Compose must re-read .env and env_file inputs.
    pub async fn up(&self, name: &str) -> Result<()> {
        let service = self.service(name)?;
        if let Some(owner) = &service.generated_by {
            let config = self.config()?;
            if let Some(application) = config
                .resolved_plugins
                .get(&owner.instance)
                .and_then(|p| p.application.as_ref())
            {
                self.materialize_plugin_source(&owner.instance, application)?;
            }
        }
        self.ensure_source(&service)?;
        self.backends.get(&service.kind).up(name, &service).await?;
        self.state.event("lifecycle", Some(name), "up completed")?;
        Ok(())
    }
    pub async fn logs(&self, name: &str, lines: usize) -> Result<String> {
        let service = self.service(name)?;
        self.backends
            .get(&service.kind)
            .logs(name, &service, lines)
            .await
    }
    pub async fn compose_operation(&self, name: &str, operation: &str) -> Result<()> {
        let service = self.service(name)?;
        if service.kind != ServiceType::Compose {
            bail!("service {name} is not a compose service");
        }
        let backend = self.backends.get(&service.kind);
        match operation {
            "pull" => backend.pull(name, &service).await,
            "build" => backend.build(name, &service).await,
            _ => bail!("unsupported compose operation {operation}"),
        }
    }
    pub async fn deploy(&self, name: &str, trigger: &str, retry: bool) -> Result<DeploymentRecord> {
        let service = self.service(name)?;
        self.deployer
            .deploy(
                name,
                &service,
                self.backends.get(&service.kind),
                trigger,
                retry,
            )
            .await
    }
    pub fn deployment_history(&self, name: &str) -> Result<Vec<DeploymentRecord>> {
        self.service(name)?;
        Ok(self
            .state
            .snapshot()
            .services
            .get(name)
            .map(|s| s.deployments.clone())
            .unwrap_or_default())
    }
    pub fn deployment_log(&self, name: &str, id: Option<&str>) -> Result<String> {
        let history = self.deployment_history(name)?;
        let record = match id {
            Some(id) => history.iter().find(|r| r.id == id),
            None => history.last(),
        }
        .context("deployment not found")?;
        Ok(fs::read_to_string(&record.log_file)?)
    }

    pub fn describe(&self, name: &str) -> Result<Value> {
        let service = self.service(name)?;
        let mut value = serde_json::to_value(&service)?;
        if let Some(object) = value.as_object_mut() {
            object.insert("name".into(), json!(name));
            object.insert(
                "environment".into(),
                json!(service.environment.keys().collect::<Vec<_>>()),
            );
            if service.env_file.is_some() {
                object.remove("env_file");
                object.insert("envFile".into(), json!("configured (value hidden)"));
            }
            if service.kind == ServiceType::Compose {
                let directory = expand_path(service.directory.as_deref().unwrap())?;
                let files = service.compose_files();
                object.remove("file");
                object.insert("files".into(), json!(files));
                object.insert(
                    "resolvedFiles".into(),
                    json!(
                        service
                            .compose_files()
                            .into_iter()
                            .map(|file| crate::config::resolve_compose_file(&directory, file))
                            .collect::<Result<Vec<_>>>()?
                    ),
                );
            }
        }
        Ok(value)
    }
    pub fn list(&self) -> Result<Vec<Value>> {
        let config = self.config()?;
        let valid = config.services.iter().map(|(name, service)| {
            json!({"name":name,"type":service.kind,"enabled":service.enabled,"description":service.description,"valid":true})
        });
        let invalid = config.invalid_services.iter().map(|(name, invalid)| {
            json!({"name":name,"type":invalid.service.kind,"enabled":invalid.service.enabled,"description":invalid.service.description,"valid":false,"error":invalid.reason})
        });
        let mut rows: Vec<Value> = valid.chain(invalid).collect();
        rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        Ok(rows)
    }

    pub fn discover(&self, query: Option<&str>) -> Result<crate::discovery::DiscoveryReport> {
        let home = dirs::home_dir().context("cannot determine home directory")?;
        let user = home.join("Library/LaunchAgents");
        let generated = self.paths.generated.join("launchd");
        Ok(crate::discovery::discover(
            &self.config()?,
            self.runner.as_ref(),
            &[
                (&user, "user"),
                (&generated, "user"),
                (Path::new("/Library/LaunchDaemons"), "system"),
            ],
            query,
        ))
    }

    pub fn agent_context_data(&self, name: Option<&str>) -> Result<Value> {
        let config = self.config()?;
        if let Some(name) = name
            && !config.contains_service(name)
        {
            bail!(
                "unknown service {name:?}; run `vanityctl discover` to find unregistered resources"
            );
        }
        let loops = self.hand_rolled_deployers(&config);
        let services: Vec<_> = config
            .services
            .iter()
            .filter(|(n, _)| name.is_none_or(|name| name == n.as_str()))
            .map(|(name, s)| {
                let mut commands = json!({"status":["vanityctl","status",name,"--json"],"up":["vanityctl","up",name],
                    "logs":["vanityctl","logs",name],"restart":["vanityctl","restart",name]});
                let deploy = match (&s.source, &s.deploy) {
                    (Some(source), deploy) => {
                        commands["deploy"] = json!(["vanityctl","deploy",name]);
                        commands["deployLogs"] = json!(["vanityctl","deploy","logs",name]);
                        json!({"auto":deploy.as_ref().is_some_and(|d| d.auto),"branch":source.branch,
                            "interval":DeployCoordinator::polling_interval(s).map(|i| format!("{}s", i.as_secs())),
                            "restart":(s.kind == ServiceType::Process).then(|| deploy.as_ref().and_then(|d| d.restart.clone()))})
                    }
                    (None, _) => {
                        let mut init = vec!["vanityctl","deploy","init",name,"--repo","<git-url>"];
                        if s.kind == ServiceType::Process {
                            init.extend(["--restart","<always|never|when-changed>"]);
                        }
                        commands["setupDeploy"] = json!(init);
                        Value::Null
                    }
                };
                let hand_rolled: Vec<String> = loops.iter().filter(|d| d.target == *name).map(|d| d.advice()).collect();
                json!({"name":name,"type":s.kind,"description":s.description,
                    "directory":s.directory,"files":if s.kind == ServiceType::Compose {s.compose_files()} else {vec![]},
                    "gitDeployment":s.source.is_some(),"deploy":deploy,"handRolledDeployers":hand_rolled,
                    "environmentKeys":s.environment.keys().collect::<Vec<_>>(),"commands":commands})
            })
            .collect();
        let invalid: Vec<_> = config
            .invalid_services
            .iter()
            .filter(|(n, _)| name.is_none_or(|name| name == n.as_str()))
            .map(|(name, invalid)| json!({"name":name,"type":invalid.service.kind,"description":invalid.service.description,"error":invalid.reason}))
            .collect();
        Ok(
            json!({"schemaVersion":1,"services":services,"invalidServices":invalid,"config":self.paths.config,
            "guidance":"Use up SERVICE for initial creation and config/env changes; start only resumes existing resources. Global apply reconciles every configured service. Use discover for unregistered resources; discovery never adopts them. To deploy a service automatically from Git, run commands.setupDeploy (a dry run; add --execute) instead of writing a watcher script, launchd job or extra clone."}),
        )
    }

    pub async fn run_job(&self, name: &str) -> Result<JobRun> {
        let service = self.service(name)?;
        if service.kind != ServiceType::Job {
            bail!("service {name} is not a job");
        }
        let command = expand_path(service.command.as_deref().unwrap())?;
        let cwd = service.directory.as_deref().map(expand_path).transpose()?;
        let started_at = Utc::now();
        let timer = Instant::now();
        let output = self.runner.run(
            command.to_str().context("job command is not valid UTF-8")?,
            &service.args,
            cwd.as_deref(),
        );
        let log_path = self
            .paths
            .logs
            .join("jobs")
            .join(name)
            .join(format!("{}.log", started_at.format("%Y%m%dT%H%M%S")));
        fs::create_dir_all(log_path.parent().unwrap())?;
        let (exit_code, body) = match output {
            Ok(out) => (out.code, format!("{}{}", out.stdout, out.stderr)),
            Err(error) => (1, format!("{error:#}\n")),
        };
        fs::write(&log_path, body)?;
        let run = JobRun {
            started_at,
            duration_ms: timer.elapsed().as_millis() as u64,
            exit_code,
            log_file: log_path.display().to_string(),
        };
        self.state.update(|state| {
            state
                .services
                .entry(name.into())
                .or_default()
                .job_runs
                .push(run.clone())
        })?;
        self.state.event(
            "job",
            Some(name),
            format!("job finished with exit code {exit_code}"),
        )?;
        Ok(run)
    }
    pub fn job_history(&self, name: &str) -> Result<Vec<JobRun>> {
        let svc = self.service(name)?;
        if svc.kind != ServiceType::Job {
            bail!("service {name} is not a job");
        }
        Ok(self
            .state
            .snapshot()
            .services
            .get(name)
            .map(|s| s.job_runs.clone())
            .unwrap_or_default())
    }
    pub async fn set_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        let mut service = self.service(name)?;
        if service.kind != ServiceType::Job {
            bail!("enable/disable is supported for scheduled jobs");
        }
        service.enabled = enabled;
        self.backends
            .get(&service.kind)
            .apply(name, &service)
            .await?;
        self.state.update(|s| {
            s.services.entry(name.into()).or_default().enabled_override = Some(enabled)
        })?;
        self.state.event(
            "job",
            Some(name),
            format!(
                "job {} (runtime override; apply restores YAML)",
                if enabled { "enabled" } else { "disabled" }
            ),
        )?;
        Ok(())
    }
    pub fn set_auto_deploy(&self, name: &str, enabled: bool) -> Result<()> {
        let service = self.service(name)?;
        if service.source.is_none() {
            bail!("service {name} has no Git source");
        }
        self.state.update(|s| {
            let state = s.services.entry(name.into()).or_default();
            state.auto_deploy_override = Some(enabled);
            state.deployment.auto = enabled;
        })?;
        self.state.event(
            "deployment",
            Some(name),
            format!(
                "auto-deploy {} (runtime override; apply restores YAML)",
                if enabled { "enabled" } else { "disabled" }
            ),
        )
    }

    pub async fn dns_status(&self) -> Result<DnsStatus> {
        let config = self.config()?.dns.context("DNS is not configured")?;
        self.dns.status(&config).await
    }
    pub async fn dns_reconcile(&self) -> Result<DnsStatus> {
        let config = self.config()?.dns.context("DNS is not configured")?;
        self.dns.reconcile(&config).await
    }
    pub fn events(&self) -> Vec<Event> {
        self.state.snapshot().events
    }

    pub fn doctor(&self) -> DoctorReport {
        let mut checks = vec![];
        checks.push(check_command(&self.runner, "git", &["--version"]));
        checks.push(check_command(&self.runner, "docker", &["info"]));
        #[cfg(target_os = "macos")]
        checks.push(check_command(&self.runner, "launchctl", &["version"]));
        let mut advisories = vec![];
        match self.config() {
            Ok(config) => {
                advisories = self.deploy_advisories(&config);
                let problems = config.problems();
                checks.push(DoctorCheck {
                    name: "configuration".into(),
                    ok: problems.is_empty(),
                    detail: if problems.is_empty() {
                        format!("{} is valid", self.paths.config.display())
                    } else {
                        problems.join("; ")
                    },
                });
            }
            Err(e) => checks.push(DoctorCheck {
                name: "configuration".into(),
                ok: false,
                detail: format!("{e:#}"),
            }),
        }
        let healthy = checks.iter().all(|c| c.ok);
        DoctorReport {
            healthy,
            version: env!("CARGO_PKG_VERSION").into(),
            os: std::env::consts::OS.into(),
            hostname: hostname(),
            config: self.paths.config.display().to_string(),
            resources: self.host_resources(),
            checks,
            advisories,
        }
    }

    fn deploy_advisories(&self, config: &HostConfig) -> Vec<String> {
        let loops = self
            .hand_rolled_deployers(config)
            .into_iter()
            .map(|d| d.advice());
        let silent = config
            .services
            .iter()
            .filter(|(_, s)| {
                s.kind == ServiceType::Process
                    && s.source.is_some()
                    && s.deploy.as_ref().is_none_or(|d| d.restart.is_none())
            })
            .map(|(name, _)| {
                format!("`{name}` deploys rebuild the checkout but never restart the process; set deploy.restart to always, never or when-changed")
            });
        loops.chain(silent).collect()
    }

    fn hand_rolled_deployers(&self, config: &HostConfig) -> Vec<HandRolledDeployer> {
        dirs::home_dir()
            .map(|home| find_hand_rolled_deployers(config, &home.join("Library/LaunchAgents")))
            .unwrap_or_default()
    }
    fn host_resources(&self) -> HostResources {
        let mut system = self
            .system
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        system.refresh_cpu_usage();

        #[cfg(target_os = "macos")]
        let (gpu_percent, gpu_memory_bytes) = self
            .runner
            .run(
                "ioreg",
                &[
                    "-r".into(),
                    "-c".into(),
                    "AGXAccelerator".into(),
                    "-l".into(),
                    "-w".into(),
                    "0".into(),
                ],
                None,
            )
            .ok()
            .map(|output| parse_apple_gpu_metrics(&output.stdout))
            .unwrap_or((None, None));
        #[cfg(not(target_os = "macos"))]
        let (gpu_percent, gpu_memory_bytes) = (None, None);

        HostResources {
            cpu_percent: system.global_cpu_usage() as f64,
            memory_used_bytes: system.used_memory(),
            memory_total_bytes: system.total_memory(),
            gpu_percent,
            gpu_memory_bytes,
        }
    }
    pub fn agent_context(&self) -> Result<String> {
        let config = self.config()?;
        let mut out = String::from(
            "# vanityctl machine context\n\nAll managed workloads must be operated through vanityctl. Do not manually kill managed processes or replace managed containers.\n\n## Services\n",
        );
        for (name, svc) in &config.services {
            out.push_str(&format!(
                "- `{name}` ({:?}): {}\n",
                svc.kind,
                svc.description.as_deref().unwrap_or("no description")
            ));
        }
        for (name, invalid) in &config.invalid_services {
            out.push_str(&format!(
                "- `{name}` ({:?}): INVALID, cannot be operated until fixed: {}\n",
                invalid.service.kind, invalid.reason
            ));
        }
        out.push_str("\nStart with `vanityctl agent-context <service> --json` for focused metadata and operation commands. Use `vanityctl discover <query> --json` for unregistered resources; discovery never adopts them. Use `vanityctl up <service>` for initial creation and configuration/environment changes. `start` only resumes existing resources; global `apply` reconciles every service.\n");
        out.push_str("Useful commands: `vanityctl status <service> --json`, `vanityctl logs <service> --lines 50`, `vanityctl restart <service>`, and `vanityctl deploy <service>` for configured Git deployments.\n");
        out.push_str("To deploy a service automatically from Git, run `vanityctl deploy init <service> --repo URL` (dry run; add --execute). Do not write a watcher script, launchd job or extra clone for it.\n");
        for advisory in self.deploy_advisories(&config) {
            out.push_str(&format!("- WARNING: {advisory}\n"));
        }
        Ok(out)
    }

    /// Keeps one poll worker per Git-backed service. The registry is re-read
    /// periodically, so `deploy init` takes effect without restarting hostd.
    pub fn start_auto_deployers(self: &Arc<Self>) -> Result<()> {
        self.config()?;
        let manager = self.clone();
        let workers = Arc::new(Mutex::new(HashSet::<String>::new()));
        tokio::spawn(async move {
            loop {
                if let Ok(config) = manager.config() {
                    for (name, service) in config.services {
                        if service.source.is_some() && workers.lock().unwrap().insert(name.clone())
                        {
                            manager.spawn_poll_worker(name, workers.clone());
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
        Ok(())
    }

    fn spawn_poll_worker(self: &Arc<Self>, name: String, workers: Arc<Mutex<HashSet<String>>>) {
        let manager = self.clone();
        tokio::spawn(async move {
            let mut last_poll = std::time::Instant::now();
            loop {
                let Ok(current) = manager.service(&name) else {
                    break;
                };
                if current.source.is_none() {
                    break;
                }
                // Re-read the interval at least every 30 s, so a shorter interval applies soon.
                let interval = DeployCoordinator::polling_interval(&current)
                    .unwrap_or(std::time::Duration::from_secs(60));
                let elapsed = last_poll.elapsed();
                if elapsed < interval {
                    tokio::time::sleep(
                        (interval - elapsed).min(std::time::Duration::from_secs(30)),
                    )
                    .await;
                    continue;
                }
                last_poll = std::time::Instant::now();
                if let Err(error) = manager.poll_once(&name).await {
                    let _ = manager.state.event(
                        "deployment",
                        Some(&name),
                        format!("poll failed: {error:#}"),
                    );
                }
            }
            workers.lock().unwrap().remove(&name);
        });
    }

    async fn poll_once(&self, name: &str) -> Result<()> {
        let current = self.service(name)?;
        let Some(_) = current.source else {
            return Ok(());
        };
        let snapshot = self.state.snapshot();
        let state = snapshot.services.get(name);
        if !auto_deploys(&current, state) {
            return Ok(());
        }
        let remote = self.deployer.remote_commit(&current)?;
        let local = state.and_then(|s| s.deployment.deployed_commit.as_deref());
        let failed = state.and_then(|s| s.failed_commit.as_deref());
        if local != Some(&remote) && failed != Some(&remote) {
            self.deploy(name, "git-poll", false).await?;
        }
        Ok(())
    }

    pub fn start_dns_reconciler(self: &Arc<Self>) -> Result<()> {
        let Some(dns) = self.config()?.dns else {
            return Ok(());
        };
        let interval = crate::config::parse_duration(&dns.interval)?;
        let manager = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(error) = manager.dns_reconcile().await {
                    let message = format!("DNS reconciliation failed: {error:#}");
                    let _ = manager
                        .state
                        .update(|state| state.dns_error = Some(message.clone()));
                    let _ = manager.state.event("dns", None, message);
                }
            }
        });
        Ok(())
    }
}

/// Whether hostd polls this service: the runtime override if one is set,
/// otherwise `deploy.auto` from the configuration.
fn auto_deploys(service: &Service, state: Option<&ServiceState>) -> bool {
    state
        .and_then(|s| s.auto_deploy_override)
        .unwrap_or_else(|| service.deploy.as_ref().is_some_and(|d| d.auto))
}

fn invalid_status(name: &str, invalid: &InvalidService) -> ServiceStatus {
    ServiceStatus {
        name: name.to_owned(),
        kind: invalid.service.kind.clone(),
        state: RuntimeState::Invalid,
        health: Some("invalid".into()),
        uptime_seconds: None,
        cpu_percent: None,
        memory_bytes: None,
        pid: None,
        ports: invalid.service.ports.clone(),
        details: Some(invalid.reason.clone()),
        deployment: None,
        latest_job: None,
    }
}

fn check_command(runner: &SharedRunner, name: &str, args: &[&str]) -> DoctorCheck {
    match runner.run(
        name,
        &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        None,
    ) {
        Ok(out) => DoctorCheck {
            name: name.into(),
            ok: true,
            detail: out.stdout.lines().next().unwrap_or("available").into(),
        },
        Err(error) => DoctorCheck {
            name: name.into(),
            ok: false,
            detail: error.to_string(),
        },
    }
}

fn remove_temporary(path: &Path) {
    if path.exists() {
        let _ = fs::remove_dir_all(path);
    }
}

fn write_json_atomically(path: &Path, value: &impl Serialize) -> Result<()> {
    fs::create_dir_all(path.parent().context("state marker has no parent")?)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    fs::rename(temporary, path)?;
    Ok(())
}
fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(any(target_os = "macos", test))]
fn parse_apple_gpu_metrics(output: &str) -> (Option<f64>, Option<u64>) {
    let value_after = |key: &str| {
        output.split(key).nth(1).and_then(|tail| {
            tail.split_once('=')
                .map(|(_, value)| value)
                .and_then(|value| {
                    value
                        .trim_start()
                        .split(|c: char| !c.is_ascii_digit() && c != '.')
                        .find(|part| !part.is_empty())
                })
                .and_then(|value| value.parse::<f64>().ok())
        })
    };
    (
        value_after("Device Utilization %"),
        value_after("In use system memory\"").map(|value| value as u64),
    )
}

#[cfg(test)]
mod metrics_tests {
    use super::parse_apple_gpu_metrics;

    #[test]
    fn parses_apple_gpu_utilization_and_memory() {
        let input = r#""PerformanceStatistics" = {"In use system memory"=1007599616,"Device Utilization %"=71}"#;
        assert_eq!(
            parse_apple_gpu_metrics(input),
            (Some(71.0), Some(1_007_599_616))
        );
    }
}
