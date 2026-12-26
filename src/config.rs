use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::{DeployRestart, DeployTrigger, DnsConfig, Service, ServiceType};
use crate::plugin::{PluginDefinition, PluginResolution, resolve_plugins};

#[derive(Debug, Clone)]
pub struct ConfigPaths {
    pub root: PathBuf,
    pub config: PathBuf,
    pub services: PathBuf,
    pub state: PathBuf,
    pub logs: PathBuf,
    pub generated: PathBuf,
    pub plugins: PathBuf,
}

impl ConfigPaths {
    pub fn discover() -> Result<Self> {
        if let Ok(path) = env::var("VANITYCTL_CONFIG") {
            let config = expand_path(&path)?;
            let root = config
                .parent()
                .context("VANITYCTL_CONFIG has no parent")?
                .to_path_buf();
            return Ok(Self::from_root_and_config(root, config));
        }
        let root = dirs::home_dir()
            .context("cannot determine home directory")?
            .join(".vanityctl");
        Ok(Self::from_root_and_config(
            root.clone(),
            root.join("config.yaml"),
        ))
    }

    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self::from_root_and_config(root.clone(), root.join("config.yaml"))
    }

    fn from_root_and_config(root: PathBuf, config: PathBuf) -> Self {
        Self {
            config,
            services: root.join("services"),
            state: root.join("state"),
            logs: root.join("logs"),
            generated: root.join("generated"),
            plugins: root.join("plugins"),
            root,
        }
    }

    pub fn ensure_runtime_dirs(&self) -> Result<()> {
        for path in [&self.state, &self.logs, &self.generated, &self.plugins] {
            fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default)]
    pub token_file: Option<String>,
    /// Expose only explicitly allowlisted, non-mutating API routes without a token.
    #[serde(default)]
    pub public_read_only: bool,
}

fn default_listen() -> String {
    "127.0.0.1:7788".into()
}
impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            token_env: None,
            token_file: None,
            public_read_only: false,
        }
    }
}

impl ApiConfig {
    pub fn resolve_token(&self) -> Result<Option<String>> {
        let token = match (&self.token_env, &self.token_file) {
            (Some(_), Some(_)) => bail!("api may set either token_env or token_file, not both"),
            (Some(name), None) => Some(
                env::var(name)
                    .with_context(|| format!("read API token from environment variable {name}"))?,
            ),
            (None, Some(path)) => Some(
                fs::read_to_string(expand_path(path)?)
                    .with_context(|| format!("read API token file {path}"))?,
            ),
            (None, None) => None,
        };
        Ok(token
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()))
    }

    fn has_token_source(&self) -> bool {
        self.token_env.is_some() || self.token_file.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
    #[serde(default)]
    pub dns: Option<DnsConfig>,
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginDefinition>,
    #[serde(skip)]
    pub resolved_plugins: BTreeMap<String, PluginResolution>,
    /// Services set aside at load time because something they need on this
    /// machine is missing. See [`InvalidService`].
    #[serde(skip)]
    pub invalid_services: BTreeMap<String, InvalidService>,
    /// Why the configured DNS credentials cannot be read, if they cannot.
    #[serde(skip)]
    pub dns_problem: Option<String>,
}

fn default_version() -> u32 {
    1
}

/// A service whose entry parsed and validated, but which points at something
/// on the machine that is missing or unusable right now (for example, a
/// deleted Compose directory). Loading keeps it out of `services` so every
/// other service stays controllable, and remembers why so commands can show it.
#[derive(Debug, Clone)]
pub struct InvalidService {
    pub service: Service,
    pub reason: String,
}

impl HostConfig {
    pub fn load(paths: &ConfigPaths) -> Result<Self> {
        let body = fs::read_to_string(&paths.config).with_context(|| {
            format!(
                "read {}; create it or set VANITYCTL_CONFIG",
                paths.config.display()
            )
        })?;
        let mut config: HostConfig = serde_yaml::from_str(&body)
            .with_context(|| format!("parse {}", paths.config.display()))?;
        if paths.services.is_dir() {
            let mut entries: Vec<_> = fs::read_dir(&paths.services)?
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| matches!(p.extension().and_then(|x| x.to_str()), Some("yaml" | "yml")))
                .collect();
            entries.sort();
            for path in entries {
                let body = fs::read_to_string(&path)?;
                let fragment: ServiceFragment = serde_yaml::from_str(&body)
                    .with_context(|| format!("parse {}", path.display()))?;
                for (name, service) in fragment.services {
                    if config.services.insert(name.clone(), service).is_some() {
                        bail!("duplicate service {name:?} in {}", path.display());
                    }
                }
            }
        }
        resolve_plugins(&mut config, paths)?;
        config.validate()?;
        config.set_aside_unavailable_services();
        Ok(config)
    }

    /// Environment problems found while loading: services set aside as
    /// invalid, and DNS credentials that cannot be read. Configuration errors
    /// never get here because they fail `load` outright.
    pub fn problems(&self) -> Vec<String> {
        self.invalid_services
            .values()
            .map(|invalid| invalid.reason.clone())
            .chain(self.dns_problem.clone())
            .collect()
    }

    pub fn contains_service(&self, name: &str) -> bool {
        self.services.contains_key(name) || self.invalid_services.contains_key(name)
    }

    /// Checks everything that can be decided from the configuration text alone,
    /// and reports every such problem at once.
    pub fn validate(&self) -> Result<()> {
        let mut problems = Vec::new();
        if let Err(error) = self.validate_globals() {
            problems.push(error);
        }
        for (name, service) in &self.services {
            if let Err(error) = validate_service_config(name, service) {
                problems.push(error);
            }
        }
        match problems.len() {
            0 => Ok(()),
            1 => Err(problems.remove(0)),
            count => bail!(
                "configuration has {count} problems:\n{}",
                problems
                    .iter()
                    .map(|error| format!("- {error:#}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        }
    }

    fn set_aside_unavailable_services(&mut self) {
        let unavailable: Vec<_> = self
            .services
            .iter()
            .filter_map(|(name, service)| {
                check_service_environment(name, service)
                    .err()
                    .map(|error| (name.clone(), format!("{error:#}")))
            })
            .collect();
        for (name, reason) in unavailable {
            let service = self.services.remove(&name).expect("service listed above");
            self.invalid_services
                .insert(name, InvalidService { service, reason });
        }
        self.dns_problem = self.dns.as_ref().and_then(|dns| {
            dns.credentials
                .as_ref()
                .or(dns.token_file.as_ref())
                .and_then(|path| read_private_file(path, "DNS credentials").err())
                .map(|error| format!("{error:#}"))
        });
    }

    fn validate_globals(&self) -> Result<()> {
        if self.version != 1 {
            bail!("unsupported config version {}; expected 1", self.version);
        }
        if !self.api.listen.starts_with("127.0.0.1:")
            && !self.api.listen.starts_with("[::1]:")
            && !self.api.has_token_source()
        {
            bail!("non-loopback api.listen requires api.token_env or api.token_file");
        }
        if self.api.token_env.is_some() && self.api.token_file.is_some() {
            bail!("api may set either token_env or token_file, not both");
        }
        if self.api.public_read_only && !self.api.has_token_source() {
            bail!(
                "api.public_read_only requires api.token_env or api.token_file so mutating routes remain protected"
            );
        }
        if let Some(dns) = &self.dns {
            if dns.provider != "cloudflare" {
                bail!(
                    "dns.provider {:?} is unsupported; V0 supports cloudflare",
                    dns.provider
                );
            }
            parse_duration(&dns.interval).context("invalid dns.interval")?;
            let credential_sources = [
                dns.credentials.is_some(),
                dns.token_env.is_some(),
                dns.token_file.is_some(),
            ]
            .into_iter()
            .filter(|configured| *configured)
            .count();
            if credential_sources != 1 {
                bail!(
                    "dns requires exactly one credential source: credentials, token_env, or token_file"
                );
            }
            if dns.dynamic.is_empty() && dns.records.is_empty() {
                bail!("dns requires at least one dynamic hostname or record");
            }
            let mut names = HashSet::new();
            for record in dns.effective_records() {
                if record.name.trim().is_empty() || !record.name.contains('.') {
                    bail!("DNS record names must be fully qualified hostnames");
                }
                if !names.insert(record.name.clone()) {
                    bail!("duplicate DNS record {}", record.name);
                }
            }
        }
        Ok(())
    }
}

/// Fully checks one service: its configuration and the files and directories
/// it needs on this machine.
pub fn validate_service(name: &str, service: &Service) -> Result<()> {
    validate_service_config(name, service)?;
    check_service_environment(name, service)
}

/// Checks that need only the configuration text. Failures here make the whole
/// configuration fail to load, because the entry is wrong or ambiguous and no
/// change on the machine can fix it.
fn validate_service_config(name: &str, svc: &Service) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("service name {name:?} may only contain letters, numbers, '-' and '_'");
    }
    match svc.kind {
        ServiceType::Docker if svc.image.is_none() && svc.build.is_none() => {
            bail!("service {name}: docker requires image or build")
        }
        ServiceType::Compose => validate_compose_config(name, svc)?,
        ServiceType::Process | ServiceType::Job if svc.command.is_none() => {
            bail!("service {name}: {:?} requires command", svc.kind)
        }
        ServiceType::Plugin => {
            bail!("service {name}: unresolved plugin declaration; check its plugin source")
        }
        _ => {}
    }
    if svc.kind == ServiceType::Job && svc.schedule.is_none() {
        bail!("service {name}: job requires schedule");
    }
    if let Some(schedule) = &svc.schedule {
        validate_schedule(schedule)
            .with_context(|| format!("service {name}: invalid job schedule"))?;
    }
    if svc.kind != ServiceType::Job && svc.schedule.is_some() {
        bail!("service {name}: schedule is only valid for jobs");
    }
    if svc.kind == ServiceType::Job && !matches!(svc.restart, crate::model::RestartPolicy::No) {
        bail!("service {name}: scheduled jobs cannot set restart");
    }
    if svc.throttle_interval == Some(0) {
        bail!("service {name}: throttle_interval must be greater than zero");
    }
    let has_launchd_options = svc.run_at_load.is_some()
        || svc.throttle_interval.is_some()
        || svc.process_type.is_some()
        || svc.low_priority_io.is_some()
        || svc.resource_limits.is_some();
    if !matches!(svc.kind, ServiceType::Process | ServiceType::Job) && has_launchd_options {
        bail!(
            "service {name}: run_at_load, throttle_interval, process_type, low_priority_io, and resource_limits are only valid for process and job services"
        );
    }
    if svc.kind != ServiceType::Compose && (svc.file.is_some() || svc.files.is_some()) {
        bail!("service {name}: file and files are only valid for compose services");
    }
    if svc.plugin.is_some() || !svc.config.is_empty() || !svc.secrets.is_empty() {
        bail!(
            "service {name}: plugin, config, and secrets are only valid on type: plugin declarations"
        );
    }
    if let Some(source) = &svc.source
        && source.kind != "git"
    {
        bail!("service {name}: source.type must be git");
    }
    if let Some(deploy) = &svc.deploy {
        if deploy.auto && svc.source.is_none() {
            bail!("service {name}: deploy.auto requires source");
        }
        if deploy.auto
            && matches!(
                deploy.trigger,
                Some(DeployTrigger::Webhook | DeployTrigger::Github)
            )
        {
            bail!("service {name}: webhook triggers are reserved for a future release; use poll");
        }
        if let Some(DeployTrigger::Poll { interval }) = &deploy.trigger {
            parse_duration(interval)
                .with_context(|| format!("service {name}: invalid deploy poll interval"))?;
        }
        match &deploy.restart {
            Some(_) if svc.kind != ServiceType::Process => bail!(
                "service {name}: deploy.restart is only valid for process services; docker and compose deploys already replace the workload"
            ),
            Some(DeployRestart::WhenChanged(paths)) if paths.is_empty() => {
                bail!("service {name}: deploy.restart.when-changed needs at least one path")
            }
            Some(DeployRestart::WhenChanged(paths))
                if paths.iter().any(|p| {
                    Path::new(p).is_absolute()
                        || p.split('/').all(|c| c.is_empty() || c == ".")
                        || p.split('/').any(|c| c == ".." || c == ".git")
                }) =>
            {
                bail!(
                    "service {name}: deploy.restart.when-changed paths must name files or directories inside the service directory, not the whole checkout or .git"
                )
            }
            _ => {}
        }
    }
    for value in svc.environment.values() {
        if value.contains("${") {
            bail!(
                "service {name}: environment interpolation is not supported; use env_file for secrets"
            );
        }
    }
    Ok(())
}

/// Checks the files and directories a valid entry points at. These can be
/// missing now and appear later, so a failure sets only this service aside.
fn check_service_environment(name: &str, svc: &Service) -> Result<()> {
    if svc.source.is_some() && svc.directory.is_none() {
        bail!("service {name}: source requires directory, the service's one Git checkout");
    }
    if matches!(svc.kind, ServiceType::Process | ServiceType::Job)
        && let Some(path) = &svc.env_file
    {
        read_private_file(path, &format!("service {name} env_file"))?;
    }
    if svc.kind == ServiceType::Compose {
        check_compose_environment(name, svc)?;
    }
    Ok(())
}

fn validate_compose_config(name: &str, service: &Service) -> Result<()> {
    let directory = service
        .directory
        .as_deref()
        .with_context(|| format!("service {name}: compose requires directory"))?;
    match (&service.file, &service.files) {
        (Some(_), Some(_)) => bail!(
            "service {name}: compose accepts either legacy file or files, not both; migrate to files"
        ),
        (None, None) => bail!(
            "service {name}: compose requires a non-empty files list (legacy file is also accepted)"
        ),
        (Some(file), None) if file.trim().is_empty() => {
            bail!("service {name}: compose file cannot be empty")
        }
        (None, Some(files)) if files.is_empty() => {
            bail!("service {name}: compose files must not be empty")
        }
        (None, Some(files)) if files.iter().any(|file| file.trim().is_empty()) => {
            bail!("service {name}: compose files cannot contain an empty path")
        }
        _ => {}
    }
    let directory = expand_path(directory)?;
    let mut files = HashSet::new();
    for file in service.compose_files() {
        let path = resolve_compose_file(&directory, file)?;
        if !files.insert(path.clone()) {
            bail!(
                "service {name}: compose file {} is listed more than once",
                path.display()
            );
        }
    }
    Ok(())
}

fn check_compose_environment(name: &str, service: &Service) -> Result<()> {
    let directory = expand_path(
        service
            .directory
            .as_deref()
            .expect("compose directory was validated"),
    )?;
    if !directory.exists() {
        if service.source.is_none()
            && !service
                .generated_by
                .as_ref()
                .is_some_and(|plugin| plugin.materializes_source)
        {
            bail!(
                "service {name}: compose directory {} does not exist",
                directory.display()
            );
        }
        return Ok(());
    }
    if !directory.is_dir() {
        bail!(
            "service {name}: compose directory {} is not a directory",
            directory.display()
        );
    }
    if service.source.is_some() && !directory.join(".git").exists() {
        // `apply` will clone into an existing empty directory, then the backend
        // validates every file before invoking Docker.
        return Ok(());
    }
    for file in service.compose_files() {
        let path = resolve_compose_file(&directory, file)?;
        fs::File::open(&path).with_context(|| {
            format!(
                "service {name}: compose file {} is not readable",
                path.display()
            )
        })?;
    }
    Ok(())
}

pub fn resolve_compose_file(directory: &Path, file: &str) -> Result<PathBuf> {
    let path = expand_path(file)?;
    Ok(if path.is_absolute() {
        path
    } else {
        directory.join(path)
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceFragment {
    services: BTreeMap<String, Service>,
}

pub fn expand_path(value: &str) -> Result<PathBuf> {
    if value == "~" {
        return dirs::home_dir().context("cannot determine home directory");
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return Ok(dirs::home_dir()
            .context("cannot determine home directory")?
            .join(rest));
    }
    Ok(Path::new(value).to_path_buf())
}

pub fn read_private_file(value: &str, purpose: &str) -> Result<String> {
    let path = expand_path(value)?;
    let metadata = fs::metadata(&path)
        .with_context(|| format!("read {purpose} metadata at {}", path.display()))?;
    if !metadata.is_file() {
        bail!("{purpose} {} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o077 != 0 {
            bail!(
                "{purpose} {} must not be readable or writable by group/others; run `chmod 600 {}`",
                path.display(),
                path.display()
            );
        }
    }
    fs::read_to_string(&path).with_context(|| format!("read {purpose} at {}", path.display()))
}

pub fn parse_duration(value: &str) -> Result<std::time::Duration> {
    let (digits, unit) = value.trim().split_at(
        value
            .trim()
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(value.len()),
    );
    let n: u64 = digits
        .parse()
        .context("duration must start with an integer")?;
    if n == 0 {
        bail!("duration must be greater than zero");
    }
    let seconds = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => bail!("duration unit must be s, m, or h"),
    };
    Ok(std::time::Duration::from_secs(seconds))
}

fn validate_schedule(cron: &str) -> Result<()> {
    let fields: Vec<_> = cron.split_whitespace().collect();
    if fields.len() != 5 {
        bail!("schedule must contain five cron fields");
    }
    let (minute, hour, day, month, weekday) =
        (fields[0], fields[1], fields[2], fields[3], fields[4]);
    if let Some(step) = minute.strip_prefix("*/")
        && hour == "*"
        && day == "*"
        && month == "*"
        && weekday == "*"
    {
        let value: u64 = step.parse().context("minute interval must be a number")?;
        if value == 0 {
            bail!("minute interval cannot be zero");
        }
        return Ok(());
    }
    if day == "*" && month == "*" && weekday == "*" {
        let minute: u8 = minute.parse().context("minute must be a number")?;
        let hour: u8 = hour.parse().context("hour must be a number")?;
        if minute <= 59 && hour <= 23 {
            return Ok(());
        }
    }
    bail!("V0 supports exact daily time or */N minutes")
}
