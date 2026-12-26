use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::Result;
use async_trait::async_trait;
use tempfile::{TempDir, tempdir};
use vanityctl::{
    ConfigPaths, HostConfig,
    backend::Backend,
    deploy::DeployCoordinator,
    deploy_audit::{DeployerHost, find_hand_rolled_deployers},
    deploy_init::{Checkout, DeployInit, DeployInitRequest},
    model::{DeployRestart, RuntimeState, Service, ServiceStatus},
    runner::SystemRunner,
    state::StateStore,
};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// A local upstream repository with one commit on `main`, and its file:// URL.
fn upstream(root: &Path, files: &[(&str, &str)]) -> (PathBuf, String) {
    let repo = root.join("upstream");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    for (path, body) in files {
        let path = repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "init",
        ],
    );
    let url = format!("file://{}", repo.display());
    (repo, url)
}

struct Host {
    dir: TempDir,
    paths: ConfigPaths,
    url: String,
}

impl Host {
    fn new(services_yaml: &str, files: &[(&str, &str)]) -> Self {
        let dir = tempdir().unwrap();
        let (_, url) = upstream(dir.path(), files);
        let paths = ConfigPaths::from_root(dir.path().join("vanity"));
        fs::create_dir_all(&paths.root).unwrap();
        let body = services_yaml.replace("$ROOT", &dir.path().display().to_string());
        fs::write(&paths.config, format!("version: 1\nservices:\n{body}")).unwrap();
        Self { dir, paths, url }
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    fn init(&self) -> DeployInit {
        DeployInit::new(
            self.paths.clone(),
            Arc::new(SystemRunner),
            self.root().join("LaunchAgents"),
        )
    }
    fn request(&self, service: &str, restart: Option<DeployRestart>) -> DeployInitRequest {
        DeployInitRequest {
            service: service.into(),
            repo: self.url.clone(),
            branch: "main".into(),
            interval: "30s".into(),
            auto: true,
            before: vec![],
            build: vec!["make".into()],
            after: vec![],
            restart,
        }
    }
}

const GAME: &str =
    "  game:\n    type: process\n    directory: $ROOT/checkout\n    command: ./server\n";

#[test]
fn dry_run_shows_the_plan_and_writes_nothing() {
    let host = Host::new(GAME, &[("README", "hi")]);
    let before = fs::read_to_string(&host.paths.config).unwrap();
    let plan = host
        .init()
        .run(&host.request("game", Some(DeployRestart::Always)), false)
        .unwrap();
    assert_eq!(plan.action, "planned");
    assert_eq!(plan.checkout, Checkout::WillClone);
    assert_eq!(plan.remote_commit.len(), 40);
    assert!(plan.yaml.contains("restart: always"), "{}", plan.yaml);
    assert_eq!(fs::read_to_string(&host.paths.config).unwrap(), before);
}

#[test]
fn execute_writes_a_config_that_loads() {
    let host = Host::new(GAME, &[("README", "hi")]);
    let watch = DeployRestart::WhenChanged(vec!["server".into()]);
    let result = host
        .init()
        .run(&host.request("game", Some(watch.clone())), true)
        .unwrap();
    assert_eq!(result.action, "written");
    assert!(result.backup_file.unwrap().is_file());
    let config = HostConfig::load(&host.paths).unwrap();
    let service = &config.services["game"];
    assert_eq!(service.source.as_ref().unwrap().repo, host.url);
    let deploy = service.deploy.as_ref().unwrap();
    assert!(deploy.auto);
    assert_eq!(deploy.build, vec!["make".to_string()]);
    assert_eq!(deploy.restart, Some(watch));
    assert_eq!(
        DeployCoordinator::polling_interval(service),
        Some(std::time::Duration::from_secs(30))
    );
}

#[test]
fn edits_a_json_service_fragment_in_place() {
    let host = Host::new("  {}\n", &[("README", "hi")]);
    fs::write(&host.paths.config, "version: 1\nservices: {}\n").unwrap();
    fs::create_dir_all(&host.paths.services).unwrap();
    let fragment = host.paths.services.join("web.yaml");
    fs::write(
        &fragment,
        format!(
            r#"{{"services":{{"web":{{"type":"docker","image":"nginx","directory":"{}/web","source":null,"deploy":null}}}}}}"#,
            host.root().display()
        ),
    )
    .unwrap();
    host.init().run(&host.request("web", None), true).unwrap();
    let config = HostConfig::load(&host.paths).unwrap();
    assert!(config.services["web"].source.is_some());
    assert_eq!(config.services["web"].image.as_deref(), Some("nginx"));
}

#[test]
fn process_services_must_choose_a_restart_behavior() {
    let host = Host::new(GAME, &[("README", "hi")]);
    let error = host
        .init()
        .run(&host.request("game", None), false)
        .unwrap_err();
    assert!(format!("{error:#}").contains("--restart"), "{error:#}");
}

#[test]
fn restart_is_rejected_for_containers() {
    let host = Host::new(
        "  web:\n    type: docker\n    image: nginx\n    directory: $ROOT/web\n",
        &[("README", "hi")],
    );
    assert!(
        host.init()
            .run(&host.request("web", Some(DeployRestart::Always)), false)
            .is_err()
    );
}

#[test]
fn refuses_a_checkout_of_another_repository() {
    let host = Host::new(GAME, &[("README", "hi")]);
    let other = host.root().join("other");
    fs::create_dir_all(&other).unwrap();
    let (_, other_url) = upstream(&other, &[("x", "y")]);
    git(host.root(), &["clone", "-q", &other_url, "checkout"]);
    let error = host
        .init()
        .run(&host.request("game", Some(DeployRestart::Never)), false)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("is a checkout of"),
        "{error:#}"
    );
}

#[test]
fn refuses_uncommitted_changes_and_tracked_databases() {
    let host = Host::new(GAME, &[("README", "hi"), ("data/app.db", "rows")]);
    git(host.root(), &["clone", "-q", &host.url, "checkout"]);
    let error = host
        .init()
        .run(&host.request("game", Some(DeployRestart::Never)), false)
        .unwrap_err();
    assert!(format!("{error:#}").contains("data/app.db"), "{error:#}");

    let host = Host::new(GAME, &[("README", "hi")]);
    git(host.root(), &["clone", "-q", &host.url, "checkout"]);
    fs::write(host.root().join("checkout/README"), "local edit").unwrap();
    let error = host
        .init()
        .run(&host.request("game", Some(DeployRestart::Never)), false)
        .unwrap_err();
    assert!(format!("{error:#}").contains("uncommitted"), "{error:#}");
}

#[test]
fn warns_about_untracked_data_inside_a_clean_checkout() {
    let host = Host::new(GAME, &[("README", "hi")]);
    git(host.root(), &["clone", "-q", &host.url, "checkout"]);
    fs::write(host.root().join("checkout/accounts.db"), "rows").unwrap();
    let plan = host
        .init()
        .run(&host.request("game", Some(DeployRestart::Never)), false)
        .unwrap();
    assert!(matches!(plan.checkout, Checkout::Existing { .. }));
    assert!(
        plan.warnings.iter().any(|w| w.contains("accounts.db")),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn one_checkout_per_service() {
    let host = Host::new(
        &format!(
            "{GAME}  web:\n    type: docker\n    image: nginx\n    directory: $ROOT/checkout\n    source: {{ type: git, repo: file:///elsewhere }}\n"
        ),
        &[("README", "hi")],
    );
    let error = host
        .init()
        .run(&host.request("game", Some(DeployRestart::Never)), false)
        .unwrap_err();
    assert!(format!("{error:#}").contains("own directory"), "{error:#}");
}

#[test]
fn unreachable_repository_is_reported_before_writing() {
    let host = Host::new(GAME, &[("README", "hi")]);
    let mut request = host.request("game", Some(DeployRestart::Never));
    request.repo = format!("file://{}/missing", host.root().display());
    assert!(host.init().run(&request, true).is_err());
    assert!(
        HostConfig::load(&host.paths).unwrap().services["game"]
            .source
            .is_none()
    );
}

#[test]
fn deploy_restart_config_is_validated() {
    let dir = tempdir().unwrap();
    let paths = ConfigPaths::from_root(dir.path());
    let load = |service: &str| {
        fs::write(
            &paths.config,
            format!("version: 1\nservices:\n  s:\n{service}"),
        )
        .unwrap();
        HostConfig::load(&paths)
    };
    let process = "    type: process\n    command: ./run\n    directory: /tmp/x\n    source: { type: git, repo: r }\n";
    assert!(load(&format!("{process}    deploy: {{ restart: always }}\n")).is_ok());
    let config = load(&format!(
        "{process}    deploy:\n      restart:\n        when-changed: [bin/app, server]\n"
    ))
    .unwrap();
    assert_eq!(
        config.services["s"].deploy.as_ref().unwrap().restart,
        Some(DeployRestart::WhenChanged(vec![
            "bin/app".into(),
            "server".into()
        ]))
    );
    assert!(
        load(&format!(
            "{process}    deploy: {{ restart: {{ when-changed: [/abs] }} }}\n"
        ))
        .is_err()
    );
    assert!(
        load(&format!(
            "{process}    deploy: {{ restart: {{ when-changed: [] }} }}\n"
        ))
        .is_err()
    );
    assert!(
        load("    type: docker\n    image: x\n    directory: /tmp/x\n    source: { type: git, repo: r }\n    deploy: { restart: always }\n")
            .is_err()
    );
    assert!(load("    type: docker\n    image: x\n    source: { type: git, repo: r }\n").is_err());
}

struct RestartCounter(AtomicUsize);

#[async_trait]
impl Backend for RestartCounter {
    async fn status(&self, name: &str, service: &Service) -> Result<ServiceStatus> {
        Ok(ServiceStatus {
            name: name.into(),
            kind: service.kind.clone(),
            state: RuntimeState::Running,
            health: None,
            uptime_seconds: None,
            cpu_percent: None,
            memory_bytes: None,
            pid: None,
            ports: vec![],
            details: None,
            deployment: None,
            latest_job: None,
        })
    }
    async fn apply(&self, _: &str, _: &Service) -> Result<bool> {
        Ok(false)
    }
    async fn start(&self, _: &str, _: &Service) -> Result<()> {
        Ok(())
    }
    async fn stop(&self, _: &str, _: &Service) -> Result<()> {
        Ok(())
    }
    async fn restart(&self, _: &str, _: &Service) -> Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn logs(&self, _: &str, _: &Service, _: usize) -> Result<String> {
        Ok(String::new())
    }
}

/// Deploys a process service twice from a real local repo and counts restarts.
async fn restarts_over_two_deploys(restart: &str, second_commit: &[(&str, &str)]) -> usize {
    let dir = tempdir().unwrap();
    let (repo, url) = upstream(
        dir.path(),
        &[("server/main.js", "v1"), ("site/index.html", "v1")],
    );
    let paths = ConfigPaths::from_root(dir.path().join("vanity"));
    paths.ensure_runtime_dirs().unwrap();
    let service: Service = serde_yaml::from_str(&format!(
        "type: process\ncommand: ./run\ndirectory: {}/checkout\nsource: {{ type: git, repo: '{url}' }}\ndeploy: {{ restart: {restart} }}\n",
        dir.path().display()
    ))
    .unwrap();
    let state = Arc::new(StateStore::load(&paths).unwrap());
    let coordinator = DeployCoordinator::new(Arc::new(SystemRunner), state, paths);
    let backend = RestartCounter(AtomicUsize::new(0));
    coordinator
        .deploy("game", &service, &backend, "manual", false)
        .await
        .unwrap();
    let after_first = backend.0.load(Ordering::SeqCst);
    assert_eq!(after_first, 1, "first deploy creates the watched files");
    for (path, body) in second_commit {
        fs::write(repo.join(path), body).unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "next",
        ],
    );
    coordinator
        .deploy("game", &service, &backend, "manual", false)
        .await
        .unwrap();
    backend.0.load(Ordering::SeqCst) - after_first
}

#[tokio::test]
async fn when_changed_skips_restarts_for_unwatched_changes() {
    let restarts =
        restarts_over_two_deploys("{ when-changed: [server] }", &[("site/index.html", "v2")]).await;
    assert_eq!(restarts, 0);
}

#[tokio::test]
async fn when_changed_restarts_for_watched_changes() {
    let restarts =
        restarts_over_two_deploys("{ when-changed: [server] }", &[("server/main.js", "v2")]).await;
    assert_eq!(restarts, 1);
}

#[tokio::test]
async fn always_restarts_on_every_deploy() {
    assert_eq!(
        restarts_over_two_deploys("always", &[("site/index.html", "v2")]).await,
        1
    );
}

fn audit_host(extra: impl Fn(&Path) -> String) -> (TempDir, HostConfig, PathBuf) {
    let dir = tempdir().unwrap();
    let app = dir.path().join("prawn");
    fs::create_dir_all(app.join("deploy")).unwrap();
    fs::write(
        app.join("deploy/watch.sh"),
        "#!/bin/sh\nwhile true; do\n  git fetch -q origin main\n  git reset -q --hard origin/main\n  vanityctl restart prawn\n  sleep 60\ndone\n",
    )
    .unwrap();
    let paths = ConfigPaths::from_root(dir.path().join("vanity"));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(
        &paths.config,
        format!(
            "version: 1\nservices:\n  prawn:\n    type: process\n    directory: {app}\n    command: ./server\n{extra}",
            app = app.display(),
            extra = extra(&app)
        ),
    )
    .unwrap();
    let agents = dir.path().join("LaunchAgents");
    fs::create_dir_all(&agents).unwrap();
    let config = HostConfig::load(&paths).unwrap();
    (dir, config, agents)
}

#[test]
fn flags_a_registered_service_that_runs_a_deploy_loop() {
    let (_dir, config, agents) = audit_host(|app| {
        format!(
            "  prawn-deploy:\n    type: process\n    directory: {}\n    command: /bin/sh\n    args: [deploy/watch.sh]\n",
            app.display()
        )
    });
    let found = find_hand_rolled_deployers(&config, &agents);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].target, "prawn");
    assert_eq!(
        found[0].host,
        DeployerHost::Service {
            name: "prawn-deploy".into()
        }
    );
    assert!(found[0].advice().contains("vanityctl deploy init prawn"));
}

#[test]
fn flags_a_launch_agent_that_runs_a_deploy_loop() {
    let (dir, config, agents) = audit_host(|_| String::new());
    fs::write(
        agents.join("com.prawn.autodeploy.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>com.prawn.autodeploy</string>
<key>ProgramArguments</key><array><string>/bin/sh</string><string>{}/prawn/deploy/watch.sh</string></array>
<key>StartInterval</key><integer>60</integer>
</dict></plist>"#,
            tempdir_path(&dir)
        ),
    )
    .unwrap();
    let found = find_hand_rolled_deployers(&config, &agents);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        matches!(&found[0].host, DeployerHost::Launchd { label, .. } if label == "com.prawn.autodeploy")
    );
}

#[test]
fn ignores_loops_that_serve_no_registered_service() {
    let (dir, config, agents) = audit_host(|_| String::new());
    let script = dir.path().join("billion-autodeploy");
    fs::write(
        &script,
        "git -C ~/.local/share/billion fetch origin main\ndocker compose -f /opt/billion/compose.yml up -d\n",
    )
    .unwrap();
    fs::write(
        agents.join("com.billion.autodeploy.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>com.billion.autodeploy</string>
<key>ProgramArguments</key><array><string>{}</string></array>
</dict></plist>"#,
            script.display()
        ),
    )
    .unwrap();
    assert!(find_hand_rolled_deployers(&config, &agents).is_empty());
}

fn tempdir_path(dir: &TempDir) -> String {
    dir.path().display().to_string()
}
