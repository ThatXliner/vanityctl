use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, bail};
use async_trait::async_trait;
use tempfile::tempdir;
use tokio::sync::{Notify, watch};
use vanityctl::{
    ConfigPaths, Manager,
    backend::Backend,
    deploy::DeployCoordinator,
    model::{RuntimeState, Service, ServiceStatus},
    runner::{CommandOutput, CommandRunner, RecordingRunner, SystemRunner},
    state::StateStore,
};

struct MockBackend {
    fail: AtomicBool,
    calls: AtomicUsize,
    inflight: AtomicUsize,
    max_inflight: AtomicUsize,
    publish_gate: Option<(Notify, Notify)>,
}

impl MockBackend {
    fn new(fail: bool) -> Self {
        Self {
            fail: AtomicBool::new(fail),
            calls: AtomicUsize::new(0),
            inflight: AtomicUsize::new(0),
            max_inflight: AtomicUsize::new(0),
            publish_gate: None,
        }
    }
}

#[async_trait]
impl Backend for MockBackend {
    async fn status(&self, name: &str, service: &Service) -> Result<ServiceStatus> {
        Ok(ServiceStatus {
            name: name.into(),
            kind: service.kind.clone(),
            state: RuntimeState::Stopped,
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
    async fn apply(&self, _name: &str, _service: &Service) -> Result<bool> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let active = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_inflight.fetch_max(active, Ordering::SeqCst);
        if call == 0
            && let Some((entered, release)) = &self.publish_gate
        {
            entered.notify_one();
            tokio::time::timeout(Duration::from_secs(10), release.notified()).await?;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            bail!("simulated replacement failure")
        }
        Ok(true)
    }
    async fn start(&self, _name: &str, _service: &Service) -> Result<()> {
        Ok(())
    }
    async fn stop(&self, _name: &str, _service: &Service) -> Result<()> {
        Ok(())
    }
    async fn restart(&self, _name: &str, _service: &Service) -> Result<()> {
        Ok(())
    }
    async fn logs(&self, _name: &str, _service: &Service, _lines: usize) -> Result<String> {
        Ok(String::new())
    }
}

fn fixture() -> (
    tempfile::TempDir,
    ConfigPaths,
    Service,
    Arc<RecordingRunner>,
    Arc<StateStore>,
) {
    let dir = tempdir().unwrap();
    let paths = ConfigPaths::from_root(dir.path());
    paths.ensure_runtime_dirs().unwrap();
    let source = dir.path().join("source");
    fs::create_dir_all(source.join(".git")).unwrap();
    let service: Service = serde_yaml::from_str(&format!(
        "type: docker\nimage: example:test\ndirectory: {}\nsource:\n  type: git\n  repo: git@example.invalid/repo.git\n  branch: main\ndeploy: {{ auto: true }}\n",
        source.display()
    )).unwrap();
    let runner = Arc::new(RecordingRunner::default());
    set_remote(&runner, "a");
    let state = Arc::new(StateStore::load(&paths).unwrap());
    (dir, paths, service, runner, state)
}

fn set_remote(runner: &RecordingRunner, letter: &str) -> String {
    let commit = letter.repeat(40);
    *runner.response.lock().unwrap() = Some(CommandOutput {
        stdout: format!("{commit}\trefs/heads/main\n"),
        stderr: String::new(),
        code: 0,
    });
    commit
}

async fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(value) = check() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for deploy test condition")
}

#[derive(Default)]
struct HookRunner {
    recording: RecordingRunner,
    system: Arc<SystemRunner>,
    fake_fetch: Option<&'static str>,
}

#[async_trait]
impl CommandRunner for HookRunner {
    fn run(&self, program: &str, args: &[String], cwd: Option<&Path>) -> Result<CommandOutput> {
        self.recording.run(program, args, cwd)
    }

    async fn run_for_deploy(
        self: Arc<Self>,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        timeout: Option<Duration>,
        superseded: Option<&watch::Receiver<Option<String>>>,
    ) -> Result<CommandOutput> {
        if program == "git"
            && args.first().is_some_and(|arg| arg == "fetch")
            && let Some(script) = self.fake_fetch
        {
            self.run(program, args, cwd)?;
            self.system
                .clone()
                .run_for_deploy(
                    "/bin/sh",
                    &["-c".into(), script.into()],
                    cwd,
                    timeout,
                    superseded,
                )
                .await
        } else if program == "/bin/sh" {
            self.system
                .clone()
                .run_for_deploy(program, args, cwd, timeout, superseded)
                .await
        } else {
            self.run(program, args, cwd)
        }
    }
}

fn is_running(pid: u32) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    output.status.success()
        && !String::from_utf8_lossy(&output.stdout)
            .trim_start()
            .starts_with('Z')
}

#[tokio::test]
async fn polling_supersedes_a_running_build_and_kills_its_children() {
    let dir = tempdir().unwrap();
    let paths = ConfigPaths::from_root(dir.path());
    let checkout = dir.path().join("checkout");
    fs::create_dir_all(checkout.join(".git")).unwrap();
    fs::write(&paths.config, format!(
        "version: 1\nservices:\n  web:\n    type: docker\n    image: example:test\n    directory: {}\n    source: {{ type: git, repo: 'git@example.invalid/repo.git' }}\n    deploy:\n      auto: true\n      trigger: {{ type: poll, interval: 1s }}\n      build: ['sh ./build.sh']\n",
        checkout.display()
    )).unwrap();
    fs::write(
        checkout.join("build.sh"),
        r#"
if [ -f child.pid ]; then
    for i in $(seq 1 300); do
        [ ! -f finish-build ] || exit 0
        sleep 0.05
    done
    exit 1
fi
(trap '' TERM; exec /bin/sleep 15) &
printf '%s\n' "$!" > child.pid
wait
"#,
    )
    .unwrap();
    let runner = Arc::new(HookRunner::default());
    let first = set_remote(&runner.recording, "a");
    let manager = Arc::new(Manager::new(paths.clone(), runner.clone()).unwrap());
    manager.start_auto_deployers().unwrap();

    let child: u32 = wait_for(|| {
        fs::read_to_string(checkout.join("child.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    })
    .await;
    // On the single-threaded test runtime these queries must work during the hook.
    assert!(manager.deployment_history("web").unwrap().is_empty());
    manager.status("web").await.unwrap();
    assert!(is_running(child));

    let second = set_remote(&runner.recording, "b");
    let cancelled = wait_for(|| {
        manager
            .deployment_history("web")
            .unwrap()
            .into_iter()
            .next()
    })
    .await;
    assert_eq!(cancelled.commit.as_deref(), Some(first.as_str()));
    assert_eq!(cancelled.status, "superseded");
    assert_eq!(cancelled.superseded_by.as_deref(), Some(second.as_str()));
    assert!(cancelled.error.is_none());
    assert!(
        manager
            .deployment_log("web", Some(&cancelled.id))
            .unwrap()
            .contains(&second)
    );
    assert_eq!(
        manager
            .status("web")
            .await
            .unwrap()
            .deployment
            .unwrap()
            .status
            .as_deref(),
        Some("superseded")
    );
    let state = StateStore::load(&paths).unwrap().snapshot();
    assert!(state.services["web"].failed_commit.is_none());
    assert!(state.services["web"].deployment.deployed_commit.is_none());
    wait_for(|| (!is_running(child)).then_some(())).await;

    fs::write(checkout.join("finish-build"), "").unwrap();
    let history = wait_for(|| {
        let history = manager.deployment_history("web").unwrap();
        (history.len() == 2).then_some(history)
    })
    .await;
    assert_eq!(history[1].commit.as_deref(), Some(second.as_str()));
    assert_eq!(history[1].trigger, "git-poll");
    assert_eq!(history[1].status, "success");
}

#[tokio::test]
async fn superseding_during_git_waits_for_the_current_step() {
    let (_dir, paths, service, _, state) = fixture();
    let checkout = PathBuf::from(service.directory.as_ref().unwrap());
    let runner = Arc::new(HookRunner {
        fake_fetch: Some(
            r#"
[ ! -f fetch-started ] || exit 0
touch fetch-started
for i in $(seq 1 200); do
    if [ -f release-fetch ]; then
        touch fetch-finished
        exit 0
    fi
    sleep 0.05
done
exit 1
"#,
        ),
        ..HookRunner::default()
    });
    let first = set_remote(&runner.recording, "a");
    let coordinator = Arc::new(DeployCoordinator::new(runner.clone(), state.clone(), paths));
    let backend = Arc::new(MockBackend::new(false));
    coordinator
        .poll("web", service.clone(), backend.clone())
        .await
        .unwrap();
    wait_for(|| checkout.join("fetch-started").exists().then_some(())).await;

    let latest = set_remote(&runner.recording, "b");
    coordinator
        .poll("web", service, backend.clone())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let during_fetch = state.snapshot();
    fs::write(checkout.join("release-fetch"), "").unwrap();
    assert!(
        during_fetch
            .services
            .get("web")
            .is_none_or(|svc| svc.deployments.is_empty())
    );

    let history = wait_for(|| {
        let state = state.snapshot();
        let history = &state.services.get("web")?.deployments;
        (history.len() == 2).then(|| history.clone())
    })
    .await;
    assert!(
        checkout.join("fetch-finished").exists(),
        "the first fetch must finish"
    );
    assert_eq!(history[0].commit.as_deref(), Some(first.as_str()));
    assert_eq!(history[0].status, "superseded");
    assert_eq!(history[1].commit.as_deref(), Some(latest.as_str()));
    assert_eq!(history[1].status, "success");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    let calls = runner.recording.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|(_, args)| args[0] == "checkout")
            .count(),
        1
    );
}

#[tokio::test]
async fn publishing_finishes_before_the_latest_pending_commit_runs() {
    let (_dir, paths, mut service, runner, state) = fixture();
    service.deploy.as_mut().unwrap().after = vec!["after-publish".into()];
    let coordinator = Arc::new(DeployCoordinator::new(runner.clone(), state.clone(), paths));
    let backend = Arc::new(MockBackend {
        publish_gate: Some((Notify::new(), Notify::new())),
        ..MockBackend::new(false)
    });
    let (entered, release) = backend.publish_gate.as_ref().unwrap();
    coordinator
        .poll("web", service.clone(), backend.clone())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    let skipped = set_remote(&runner, "b");
    coordinator
        .poll("web", service.clone(), backend.clone())
        .await
        .unwrap();
    let latest = set_remote(&runner, "c");
    coordinator
        .poll("web", service, backend.clone())
        .await
        .unwrap();
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    release.notify_one();

    let history = wait_for(|| {
        let snapshot = state.snapshot();
        let history = &snapshot.services.get("web")?.deployments;
        (history.len() == 2).then(|| history.clone())
    })
    .await;
    assert_eq!(history[0].commit.as_deref(), Some("a".repeat(40).as_str()));
    assert_eq!(history[1].commit.as_deref(), Some(latest.as_str()));
    assert!(history.iter().all(|entry| entry.status == "success"));
    assert_eq!(backend.max_inflight.load(Ordering::SeqCst), 1);
    let calls = runner.calls.lock().unwrap();
    assert!(!calls.iter().any(|(_, args)| args.contains(&skipped)));
    let after = calls
        .iter()
        .position(|(_, args)| args.contains(&"after-publish".into()))
        .unwrap();
    let reset = calls
        .iter()
        .position(|(_, args)| args.contains(&latest))
        .unwrap();
    assert!(after < reset);
}

#[tokio::test]
async fn failed_commit_is_recorded_and_not_retried_implicitly() {
    let (_dir, paths, service, runner, state) = fixture();
    let coordinator = Arc::new(DeployCoordinator::new(runner, state.clone(), paths));
    let backend = Arc::new(MockBackend::new(true));
    assert!(
        coordinator
            .deploy("web", service.clone(), backend.clone(), "git-poll", false)
            .await
            .is_err()
    );
    assert!(
        coordinator
            .deploy("web", service, backend.clone(), "git-poll", false)
            .await
            .is_err()
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    let snapshot = state.snapshot();
    assert_eq!(snapshot.services["web"].deployments.len(), 1);
    assert_eq!(
        snapshot.services["web"].deployment.status.as_deref(),
        Some("failed")
    );
}

#[tokio::test]
async fn deployments_for_one_service_never_overlap() {
    let (_dir, paths, service, runner, state) = fixture();
    let coordinator = Arc::new(DeployCoordinator::new(runner, state, paths));
    let backend = Arc::new(MockBackend::new(false));
    let first = {
        let c = coordinator.clone();
        let b = backend.clone();
        let s = service.clone();
        tokio::spawn(async move { c.deploy("web", s, b, "manual", false).await })
    };
    let second = {
        let c = coordinator.clone();
        let b = backend.clone();
        let s = service.clone();
        tokio::spawn(async move { c.deploy("web", s, b, "manual", false).await })
    };
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
    assert_eq!(backend.max_inflight.load(Ordering::SeqCst), 1);
}

#[test]
fn a_command_past_its_timeout_is_killed_with_its_children() {
    use vanityctl::runner::{CommandRunner, SystemRunner};
    let dir = tempdir().unwrap();
    let marker = dir.path().join("child-survived");
    let started = std::time::Instant::now();
    let error = SystemRunner
        .run_with_timeout(
            "/bin/sh",
            &[
                "-c".into(),
                format!("(sleep 2; touch {}) & sleep 30", marker.display()),
            ],
            None,
            Duration::from_millis(500),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    assert!(started.elapsed() < Duration::from_secs(5));
    std::thread::sleep(Duration::from_secs(3));
    assert!(!marker.exists(), "the background child was not killed");
}

fn git(cwd: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn git_checkout(root: &Path) -> (PathBuf, PathBuf) {
    let upstream = root.join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q", "-b", "main"]);
    git(
        &upstream,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let checkout = root.join("checkout");
    git(
        root,
        &[
            "clone",
            "-q",
            &format!("file://{}", upstream.display()),
            "checkout",
        ],
    );
    (upstream, checkout)
}

#[tokio::test]
async fn deploy_removes_stale_git_locks_without_following_symlinks() {
    let dir = tempdir().unwrap();
    let (upstream, checkout) = git_checkout(dir.path());
    let git_dir = checkout.join(".git");
    let locks = [
        "index.lock",
        "HEAD.lock",
        "ORIG_HEAD.lock",
        "FETCH_HEAD.lock",
        "config.lock",
        "shallow.lock",
        "packed-refs.lock",
        "refs/heads/old.lock",
        "logs/refs/heads/old.lock",
    ];
    for lock in locks {
        let path = git_dir.join(lock);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "stale").unwrap();
    }
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.lock"), "outside the checkout").unwrap();
    symlink(&outside, git_dir.join("logs/refs/external")).unwrap();

    let service: Service = serde_yaml::from_str(&format!(
        "type: docker\nimage: x\ndirectory: {}\nsource: {{ type: git, repo: 'file://{}' }}\n",
        checkout.display(),
        upstream.display()
    ))
    .unwrap();
    let paths = ConfigPaths::from_root(dir.path().join("vanity"));
    let state = Arc::new(StateStore::load(&paths).unwrap());
    let coordinator = Arc::new(DeployCoordinator::new(Arc::new(SystemRunner), state, paths));
    let record = coordinator
        .deploy(
            "web",
            service,
            Arc::new(MockBackend::new(false)),
            "manual",
            false,
        )
        .await
        .unwrap();

    assert_eq!(record.status, "success");
    let log = fs::read_to_string(record.log_file).unwrap();
    for lock in locks {
        assert!(!git_dir.join(lock).exists());
        assert!(log.contains(&format!(
            "removed stale Git lock {}",
            git_dir.join(lock).display()
        )));
    }
    assert_eq!(
        fs::read_to_string(outside.join("keep.lock")).unwrap(),
        "outside the checkout"
    );
}

#[test]
fn remote_lookup_uses_the_checkouts_git_config() {
    let dir = tempdir().unwrap();
    let (upstream, checkout) = git_checkout(dir.path());
    // Only the checkout knows how to reach this URL, as only prawn's checkout
    // knows to use the `store` credential helper on big-mac.
    git(
        &checkout,
        &[
            "config",
            &format!("url.file://{}.insteadOf", upstream.display()),
            "https://example.invalid/app.git",
        ],
    );
    let service: Service = serde_yaml::from_str(&format!(
        "type: docker\nimage: x\ndirectory: {}\nsource: {{ type: git, repo: 'https://example.invalid/app.git' }}\n",
        checkout.display()
    ))
    .unwrap();
    let paths = ConfigPaths::from_root(dir.path().join("vanity"));
    let state = Arc::new(StateStore::load(&paths).unwrap());
    let coordinator =
        DeployCoordinator::new(Arc::new(vanityctl::runner::SystemRunner), state, paths);
    assert_eq!(coordinator.remote_commit(&service).unwrap().len(), 40);
}
