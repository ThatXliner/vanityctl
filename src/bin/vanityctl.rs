use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};
use vanityctl::{
    ConfigPaths, HostConfig,
    adopt::LaunchdAdopter,
    deploy_init::{DeployInit, DeployInitRequest},
    model::DeployRestart,
    runner::SystemRunner,
};

#[derive(Parser)]
#[command(
    name = "vanityctl",
    version,
    about = "Agent-managed self-hosted hardware",
    arg_required_else_help = true
)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    #[arg(long, global = true, env = "VANITYCTL_API")]
    api: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Safely import an existing resource into vanityctl ownership
    Adopt {
        #[command(subcommand)]
        command: AdoptCommand,
    },
    List,
    /// Find existing Docker/Compose and launchd resources without changing ownership.
    Discover {
        query: Option<String>,
    },
    /// Create or reconcile one service, including Compose environment-file changes.
    Up {
        service: String,
    },
    /// Print agent onboarding instructions or set up hostd and its operations skill.
    Install {
        /// Print a prompt for your agent to install and onboard existing services; no changes.
        #[arg(long, conflicts_with_all = ["start", "codex_skill"])]
        prompt: bool,
        #[arg(long)]
        start: bool,
        #[arg(long)]
        codex_skill: bool,
    },
    #[command(alias = "ps")]
    Status {
        service: Option<String>,
    },
    Describe {
        service: String,
    },
    Start {
        service: String,
    },
    Stop {
        service: String,
    },
    Restart {
        service: String,
    },
    /// Pull images for a Compose service.
    Pull {
        service: String,
    },
    /// Build images for a Compose service.
    Build {
        service: String,
    },
    Logs {
        service: String,
        #[arg(short = 'f', long)]
        follow: bool,
        #[arg(long, default_value_t = 200)]
        lines: usize,
    },
    /// Deploy a Git-backed service now, or set up and inspect Git deploys.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Deploy {
        #[command(subcommand)]
        command: Option<DeployCommand>,
        /// Service to deploy now
        #[arg(required = true)]
        service: Option<String>,
        /// Deploy the remote commit even though it already failed
        #[arg(long)]
        retry: bool,
    },
    Apply {
        /// Validate and show resolved plugin/services without changing the machine.
        #[arg(long)]
        dry_run: bool,
    },
    /// Inspect resolved plugin instances and the bundled plugin library.
    Plugin {
        #[command(subcommand)]
        command: Option<PluginCommand>,
    },
    Run {
        service: String,
    },
    Jobs,
    History {
        service: String,
    },
    Enable {
        service: String,
    },
    Disable {
        service: String,
    },
    Doctor,
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    AgentContext {
        service: Option<String>,
    },
    Dns {
        #[command(subcommand)]
        command: Option<DnsCommand>,
    },
    Dashboard,
}

#[derive(Subcommand)]
enum AdoptCommand {
    /// Inspect and adopt an existing user LaunchAgent
    Launchd {
        label: String,
        #[arg(long = "as", value_name = "SERVICE")]
        service: String,
        /// Perform the handoff. Without this flag, only a redacted plan is shown.
        #[arg(long)]
        execute: bool,
    },
}

#[derive(Subcommand)]
enum DeployCommand {
    /// Give a registered service the built-in Git auto-deploy (dry run unless --execute).
    /// Use this instead of writing a watcher script or launchd job.
    Init(DeployInitArgs),
    History {
        service: String,
    },
    Logs {
        service: String,
    },
    /// Turn polling on until the next apply (runtime override).
    AutoEnable {
        service: String,
    },
    /// Turn polling off until the next apply (runtime override).
    AutoDisable {
        service: String,
    },
}

#[derive(Clone, clap::Args)]
struct DeployInitArgs {
    service: String,
    /// Git URL this host can fetch, e.g. git@github.com:me/app.git
    #[arg(long)]
    repo: String,
    #[arg(long, default_value = "main")]
    branch: String,
    /// How often hostd checks the branch with git ls-remote
    #[arg(long, default_value = "60s")]
    interval: String,
    /// Configure the source without automatic polling; deploy with `vanityctl deploy NAME`
    #[arg(long)]
    manual: bool,
    /// Shell command run in the checkout after reset, before build (repeatable)
    #[arg(long = "before", value_name = "CMD")]
    before: Vec<String>,
    /// Build command run in the checkout (repeatable). Put anything the restarted process needs here.
    #[arg(long = "build", value_name = "CMD")]
    build: Vec<String>,
    /// Command run after the workload is reconciled and restarted, e.g. a health check (repeatable)
    #[arg(long = "after", value_name = "CMD")]
    after: Vec<String>,
    /// Process services only: whether a deploy restarts the running process
    #[arg(long, value_enum)]
    restart: Option<RestartChoice>,
    /// Path relative to the checkout that triggers a restart when it changes (with --restart when-changed)
    #[arg(long = "watch", value_name = "PATH")]
    watch: Vec<String>,
    /// Write the configuration. Without this flag, only the plan is shown.
    #[arg(long)]
    execute: bool,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum RestartChoice {
    Always,
    Never,
    WhenChanged,
}

impl DeployInitArgs {
    fn request(self) -> Result<DeployInitRequest> {
        let restart = match (self.restart, self.watch.is_empty()) {
            (Some(RestartChoice::WhenChanged), true) => {
                bail!("--restart when-changed needs at least one --watch PATH")
            }
            (Some(RestartChoice::WhenChanged), false) => {
                Some(DeployRestart::WhenChanged(self.watch))
            }
            (_, false) => bail!("--watch is only used with --restart when-changed"),
            (Some(RestartChoice::Always), true) => Some(DeployRestart::Always),
            (Some(RestartChoice::Never), true) => Some(DeployRestart::Never),
            (None, true) => None,
        };
        Ok(DeployInitRequest {
            service: self.service,
            repo: self.repo,
            branch: self.branch,
            interval: self.interval,
            auto: !self.manual,
            before: self.before,
            build: self.build,
            after: self.after,
            restart,
        })
    }
}

#[derive(Subcommand)]
enum ConfigCommand {
    Validate,
}
#[derive(Subcommand)]
enum DnsCommand {
    Status,
    Records,
    Reconcile,
}

#[derive(Subcommand)]
enum PluginCommand {
    List,
    Describe { instance: String },
    Library,
}

struct Api {
    base: String,
    token: Option<String>,
    client: Client,
}
impl Api {
    fn discover(override_url: Option<String>) -> Result<Self> {
        let config = HostConfig::load(&ConfigPaths::discover()?)?;
        let base = override_url.unwrap_or_else(|| format!("http://{}", config.api.listen));
        let token = config.api.resolve_token()?;
        Ok(Self {
            base: base.trim_end_matches('/').into(),
            token,
            client: Client::new(),
        })
    }
    async fn request(&self, method: Method, path: &str) -> Result<Response> {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.with_context(|| {
            format!("cannot reach hostd at {}; start it with `hostd`", self.base)
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let body: Value = response.json().await.unwrap_or_default();
            bail!(
                "hostd returned {status}: {}",
                body.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("request failed")
            );
        }
        Ok(response)
    }
    async fn json(&self, method: Method, path: &str) -> Result<Value> {
        Ok(self.request(method, path).await?.json().await?)
    }
    async fn text(&self, path: &str) -> Result<String> {
        Ok(self.request(Method::GET, path).await?.text().await?)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Command::Install { prompt: true, .. } = &cli.command {
        let prompt = include_str!("../../prompts/install.md");
        if cli.json {
            print_json(
                &json!({"prompt":prompt,"source":"https://github.com/ThatXliner/vanityctl/blob/main/prompts/install.md"}),
            )?;
        } else {
            print!("{prompt}");
        }
        return Ok(());
    }
    if let Command::Install {
        start, codex_skill, ..
    } = &cli.command
    {
        let home = dirs::home_dir().context("cannot determine home directory")?;
        let hostd = std::env::current_exe()?.with_file_name("hostd");
        let codex = std::env::var_os("CODEX_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        let report = vanityctl::install::install(
            &ConfigPaths::discover()?,
            &home,
            &hostd,
            codex_skill
                .then(|| codex.join("skills/vanityctl/SKILL.md"))
                .as_deref(),
            *start,
            &SystemRunner,
        )?;
        output(serde_json::to_value(report)?, cli.json)?;
        return Ok(());
    }
    if let Command::Adopt {
        command:
            AdoptCommand::Launchd {
                label,
                service,
                execute,
            },
    } = &cli.command
    {
        let adopter =
            LaunchdAdopter::discover(ConfigPaths::discover()?, std::sync::Arc::new(SystemRunner))?;
        let result = adopter.adopt(label, service, *execute)?;
        if cli.json {
            print_json(&serde_json::to_value(result)?)?;
        } else {
            println!("{}", result.render());
        }
        return Ok(());
    }
    if let Command::Deploy {
        command: Some(DeployCommand::Init(args)),
        ..
    } = &cli.command
    {
        let home = dirs::home_dir().context("cannot determine home directory")?;
        let init = DeployInit::new(
            ConfigPaths::discover()?,
            std::sync::Arc::new(SystemRunner),
            home.join("Library/LaunchAgents"),
        );
        let result = init.run(&args.clone().request()?, args.execute)?;
        if cli.json {
            print_json(&serde_json::to_value(result)?)?;
        } else {
            print!("{}", result.render());
        }
        return Ok(());
    }
    if matches!(cli.command, Command::Config { .. }) {
        let config = HostConfig::load(&ConfigPaths::discover()?)?;
        let problems = config.problems();
        if cli.json {
            print_json(
                &json!({"valid":problems.is_empty(),"problems":problems,"services":config.services.len(),"invalidServices":config.invalid_services.len(),"plugins":config.resolved_plugins.len(),"version":config.version}),
            )?;
        } else if problems.is_empty() {
            println!(
                "configuration valid: {} services, {} plugins (schema v{})",
                config.services.len(),
                config.resolved_plugins.len(),
                config.version
            );
        } else {
            eprintln!(
                "configuration has {} environment problem(s); other services still work:",
                problems.len()
            );
            for problem in &problems {
                eprintln!("- {problem}");
            }
        }
        if !problems.is_empty() {
            std::process::exit(1);
        }
        return Ok(());
    }
    let api = Api::discover(cli.api)?;
    match cli.command {
        Command::Install { .. } => unreachable!(),
        Command::Discover { query } => {
            let mut url = reqwest::Url::parse(&format!("{}/api/discovery", api.base))?;
            if let Some(query) = query {
                url.query_pairs_mut().append_pair("query", &query);
            }
            let path = format!(
                "{}{}",
                url.path(),
                url.query().map(|q| format!("?{q}")).unwrap_or_default()
            );
            let value = api.json(Method::GET, &path).await?;
            if cli.json {
                print_json(&value)?;
            } else {
                println!("TYPE\tRESOURCE\tMANAGED AS\tLOCATION");
                for row in value["resources"].as_array().unwrap() {
                    let managed = row["managedAs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!(
                        "{}\t{}\t{}\t{}",
                        s(row, "kind"),
                        s(row, "name"),
                        if managed.is_empty() {
                            "unregistered"
                        } else {
                            &managed
                        },
                        row["directory"]
                            .as_str()
                            .or(row["plist"].as_str())
                            .unwrap_or("—")
                    );
                }
                for warning in value["warnings"].as_array().unwrap() {
                    eprintln!("{}", warning.as_str().unwrap_or_default());
                }
                println!("{}", value["note"].as_str().unwrap_or_default());
            }
        }
        Command::Up { service } => action(&api, &service, "up", cli.json).await?,
        Command::List => {
            let v = api.json(Method::GET, "/api/services").await?;
            if cli.json {
                print_json(&v)?
            } else {
                println!("NAME\tTYPE\tENABLED\tDESCRIPTION");
                for row in v.as_array().unwrap() {
                    let description = match row.get("error").and_then(Value::as_str) {
                        Some(error) => format!("INVALID: {error}"),
                        None => s(row, "description").to_owned(),
                    };
                    println!(
                        "{}\t{}\t{}\t{}",
                        s(row, "name"),
                        s(row, "type"),
                        s(row, "enabled"),
                        description
                    );
                }
            }
        }
        Command::Status { service } => {
            let path = service
                .map(|n| format!("/api/services/{n}/status"))
                .unwrap_or("/api/status".into());
            let v = api.json(Method::GET, &path).await?;
            if cli.json {
                print_json(&v)?
            } else {
                print_status(&v);
            }
        }
        Command::Describe { service } => output(
            api.json(Method::GET, &format!("/api/services/{service}"))
                .await?,
            cli.json,
        )?,
        Command::Start { service } => action(&api, &service, "start", cli.json).await?,
        Command::Stop { service } => action(&api, &service, "stop", cli.json).await?,
        Command::Restart { service } => action(&api, &service, "restart", cli.json).await?,
        Command::Pull { service } => action(&api, &service, "pull", cli.json).await?,
        Command::Build { service } => action(&api, &service, "build", cli.json).await?,
        Command::Logs {
            service,
            follow,
            lines,
        } => follow_logs(&api, &service, lines, follow).await?,
        Command::Deploy {
            command,
            service,
            retry,
        } => deploy_command(&api, command, service, retry, cli.json).await?,
        Command::Apply { dry_run } => {
            let (method, path) = if dry_run {
                (Method::GET, "/api/apply/plan")
            } else {
                (Method::POST, "/api/apply")
            };
            output(api.json(method, path).await?, cli.json)?
        }
        Command::Plugin { command } => match command.unwrap_or(PluginCommand::List) {
            PluginCommand::List => output(api.json(Method::GET, "/api/plugins").await?, cli.json)?,
            PluginCommand::Describe { instance } => output(
                api.json(Method::GET, &format!("/api/plugins/{instance}"))
                    .await?,
                cli.json,
            )?,
            PluginCommand::Library => output(
                api.json(Method::GET, "/api/plugins/library").await?,
                cli.json,
            )?,
        },
        Command::Run { service } => output(
            api.json(Method::POST, &format!("/api/jobs/{service}/run"))
                .await?,
            cli.json,
        )?,
        Command::Jobs => {
            let v = api.json(Method::GET, "/api/jobs").await?;
            if cli.json {
                print_json(&v)?
            } else {
                print_status(&v);
            }
        }
        Command::History { service } => output(
            api.json(Method::GET, &format!("/api/jobs/{service}/history"))
                .await?,
            cli.json,
        )?,
        Command::Enable { service } => {
            api.json(Method::POST, &format!("/api/jobs/{service}/enable"))
                .await?;
            println!("enabled {service} (runtime override; apply restores YAML)");
        }
        Command::Disable { service } => {
            api.json(Method::POST, &format!("/api/jobs/{service}/disable"))
                .await?;
            println!("disabled {service} (runtime override; apply restores YAML)");
        }
        Command::Doctor => output(api.json(Method::GET, "/api/system").await?, cli.json)?,
        Command::AgentContext { service } => {
            let mut url = reqwest::Url::parse(&format!("{}/api/agent-context", api.base))?;
            if let Some(service) = service {
                url.query_pairs_mut().append_pair("service", &service);
            }
            if cli.json {
                url.query_pairs_mut().append_pair("format", "json");
            }
            let path = format!(
                "{}{}",
                url.path(),
                url.query().map(|q| format!("?{q}")).unwrap_or_default()
            );
            if cli.json {
                print_json(&api.json(Method::GET, &path).await?)?;
            } else {
                print!("{}", api.text(&path).await?);
            }
        }
        Command::Dns { command } => match command.unwrap_or(DnsCommand::Status) {
            DnsCommand::Status | DnsCommand::Records => {
                output(api.json(Method::GET, "/api/dns").await?, cli.json)?
            }
            DnsCommand::Reconcile => output(
                api.json(Method::POST, "/api/dns/reconcile").await?,
                cli.json,
            )?,
        },
        Command::Dashboard => println!("{}", api.base),
        Command::Adopt { .. } => unreachable!(),
        Command::Config { .. } => unreachable!(),
    }
    Ok(())
}

async fn action(api: &Api, name: &str, action: &str, json: bool) -> Result<()> {
    api.json(Method::POST, &format!("/api/services/{name}/{action}"))
        .await?;
    if json {
        print_json(&json!({"ok":true,"service":name,"operation":action}))?;
    } else {
        println!("{action} completed for {name}");
    }
    Ok(())
}
async fn deploy_command(
    api: &Api,
    command: Option<DeployCommand>,
    service: Option<String>,
    retry: bool,
    json: bool,
) -> Result<()> {
    match command {
        None => {
            let service = service.context("usage: vanityctl deploy <service>")?;
            let q = if retry { "?retry=true" } else { "" };
            output(
                api.json(Method::POST, &format!("/api/services/{service}/deploy{q}"))
                    .await?,
                json,
            )
        }
        Some(DeployCommand::History { service }) => output(
            api.json(Method::GET, &format!("/api/services/{service}/deployments"))
                .await?,
            json,
        ),
        Some(DeployCommand::Logs { service }) => {
            print!(
                "{}",
                api.text(&format!("/api/services/{service}/deployments/logs"))
                    .await?
            );
            Ok(())
        }
        Some(DeployCommand::AutoEnable { service }) => auto_deploy(api, &service, true).await,
        Some(DeployCommand::AutoDisable { service }) => auto_deploy(api, &service, false).await,
        Some(DeployCommand::Init(_)) => unreachable!("deploy init runs without hostd"),
    }
}
async fn auto_deploy(api: &Api, service: &str, enable: bool) -> Result<()> {
    let route = if enable {
        "auto-enable"
    } else {
        "auto-disable"
    };
    api.json(
        Method::POST,
        &format!("/api/services/{service}/deploy/{route}"),
    )
    .await?;
    println!(
        "{} auto-deploy for {service} (runtime override; apply restores YAML)",
        if enable { "enabled" } else { "disabled" }
    );
    Ok(())
}
async fn follow_logs(api: &Api, name: &str, lines: usize, follow: bool) -> Result<()> {
    let path = format!("/api/services/{name}/logs?lines={lines}");
    let mut previous = api.text(&path).await?;
    println!("{previous}");
    if !follow {
        return Ok(());
    }
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let current = api.text(&path).await?;
        if let Some(new) = current.strip_prefix(&previous) {
            print!("{new}")
        } else if current != previous {
            println!("{current}")
        }
        previous = current;
    }
}
fn output(v: Value, json: bool) -> Result<()> {
    if json {
        print_json(&v)
    } else {
        println!("{}", serde_json::to_string_pretty(&v)?);
        Ok(())
    }
}
fn print_json(v: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}
fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_else(|| {
        if v.get(key).and_then(Value::as_bool) == Some(true) {
            "true"
        } else if v.get(key).and_then(Value::as_bool) == Some(false) {
            "false"
        } else {
            "—"
        }
    })
}
fn print_status(v: &Value) {
    let rows: Vec<&Value> = match v.as_array() {
        Some(a) => a.iter().collect(),
        None => vec![v],
    };
    println!("NAME\tTYPE\tSTATE\tDEPLOY\tDETAILS");
    for r in rows {
        let deploy = r
            .get("deployment")
            .and_then(|d| d.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("—");
        let details = r.get("details").and_then(Value::as_str).unwrap_or("—");
        println!(
            "{}\t{}\t{}\t{}\t{}",
            s(r, "name"),
            s(r, "type"),
            s(r, "state"),
            deploy,
            details
        );
    }
}
