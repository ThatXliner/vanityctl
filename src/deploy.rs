use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    os::{
        fd::{AsFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use rustix::{
    fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, statat, unlinkat},
    io::Errno,
};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, oneshot, watch};
use uuid::Uuid;

use crate::{
    backend::Backend,
    config::{ConfigPaths, expand_path},
    model::{DeployRestart, DeployTrigger, DeploymentRecord, Service},
    runner::{CommandOutput, SharedRunner},
    state::StateStore,
};

pub struct DeployCoordinator {
    runner: SharedRunner,
    state: Arc<StateStore>,
    paths: ConfigPaths,
    queues: StdMutex<HashMap<String, Arc<DeployQueue>>>,
}

#[derive(Default)]
struct DeployQueue {
    // Serialize remote lookups so an earlier observation cannot arrive late.
    lookup: Mutex<()>,
    work: StdMutex<DeployWork>,
}

#[derive(Default)]
struct DeployWork {
    active: Option<ActiveDeployment>,
    pending: Option<DeployRequest>,
}

struct ActiveDeployment {
    commit: String,
    // Taken at the publish cutoff under the same lock used to supersede.
    supersede: Option<watch::Sender<Option<String>>>,
}

type DeployReply = oneshot::Sender<Result<DeploymentRecord, String>>;

struct DeployRequest {
    service: Service,
    backend: Arc<dyn Backend>,
    commit: String,
    trigger: String,
    retry: bool,
    replies: Vec<DeployReply>,
}

struct PreparedDeployment {
    directory: PathBuf,
    running: Option<BTreeMap<String, String>>,
}

impl DeployCoordinator {
    pub fn new(runner: SharedRunner, state: Arc<StateStore>, paths: ConfigPaths) -> Self {
        Self {
            runner,
            state,
            paths,
            queues: StdMutex::new(HashMap::new()),
        }
    }

    pub fn remote_commit(&self, service: &Service) -> Result<String> {
        let source = service
            .source
            .as_ref()
            .context("service has no Git source")?;
        // Inside the checkout, Git uses that repository's credential settings.
        let checkout = service
            .directory
            .as_deref()
            .and_then(|d| expand_path(d).ok())
            .filter(|d| d.join(".git").exists());
        remote_commit(
            &self.runner,
            &source.repo,
            &source.branch,
            checkout.as_deref(),
        )
    }

    pub async fn deploy(
        self: &Arc<Self>,
        name: &str,
        service: Service,
        backend: Arc<dyn Backend>,
        trigger: &str,
        retry: bool,
    ) -> Result<DeploymentRecord> {
        let (reply, result) = oneshot::channel();
        self.enqueue(name, service, backend, trigger, retry, Some(reply))
            .await?;
        result
            .await
            .context("deployment worker stopped")?
            .map_err(anyhow::Error::msg)
    }

    /// Observe the branch and schedule work without waiting for deployment.
    pub async fn poll(
        self: &Arc<Self>,
        name: &str,
        service: Service,
        backend: Arc<dyn Backend>,
    ) -> Result<()> {
        self.enqueue(name, service, backend, "git-poll", false, None)
            .await
    }

    async fn enqueue(
        self: &Arc<Self>,
        name: &str,
        service: Service,
        backend: Arc<dyn Backend>,
        trigger: &str,
        retry: bool,
        reply: Option<DeployReply>,
    ) -> Result<()> {
        let queue = self
            .queues
            .lock()
            .unwrap()
            .entry(name.into())
            .or_default()
            .clone();
        let _lookup = queue.lookup.lock().await;
        let commit = {
            let coordinator = self.clone();
            let service = service.clone();
            tokio::task::spawn_blocking(move || coordinator.remote_commit(&service)).await??
        };

        let mut work = queue.work.lock().unwrap();
        let start_worker = work.active.is_none() && work.pending.is_none();
        if let Some(active) = &work.active
            && commit != active.commit
            && let Some(supersede) = &active.supersede
        {
            supersede.send_if_modified(|replacement| {
                if replacement.is_some() {
                    return false;
                }
                *replacement = Some(commit.clone());
                true
            });
        }

        if let Some(pending) = &mut work.pending
            && commit == pending.commit
        {
            if let Some(reply) = reply {
                if pending.replies.is_empty() {
                    pending.trigger = trigger.into();
                    pending.service = service;
                    pending.backend = backend;
                }
                pending.retry |= retry;
                pending.replies.push(reply);
            }
            return Ok(());
        }
        if let Some(skipped) = work.pending.take() {
            for reply in skipped.replies {
                let _ = reply.send(Err(format!(
                    "commit {} was superseded by {commit} before deployment started",
                    short(&skipped.commit)
                )));
            }
        }
        if reply.is_none()
            && let Some(active) = &work.active
            && commit == active.commit
            && active
                .supersede
                .as_ref()
                .is_none_or(|sender| sender.borrow().is_none())
        {
            return Ok(());
        }
        work.pending = Some(DeployRequest {
            service,
            backend,
            commit,
            trigger: trigger.into(),
            retry,
            replies: reply.into_iter().collect(),
        });
        drop(work);
        if start_worker {
            let coordinator = self.clone();
            let name = name.to_owned();
            let queue = queue.clone();
            tokio::spawn(async move { coordinator.run_queued(&name, &queue).await });
        }
        Ok(())
    }

    async fn run_queued(self: &Arc<Self>, name: &str, queue: &DeployQueue) {
        loop {
            let (request, superseded) = {
                let mut work = queue.work.lock().unwrap();
                let Some(request) = work.pending.take() else {
                    work.active = None;
                    return;
                };
                let (supersede, superseded) = watch::channel(None);
                work.active = Some(ActiveDeployment {
                    commit: request.commit.clone(),
                    supersede: Some(supersede),
                });
                (request, superseded)
            };

            let state = self.state.snapshot();
            let service = state.services.get(name);
            let failed = service.and_then(|s| s.failed_commit.as_deref());
            let deployed = service.and_then(|s| s.deployment.deployed_commit.as_deref());
            let commit = Some(request.commit.as_str());
            let automatic = request.replies.is_empty();
            if automatic && (commit == deployed || commit == failed) {
                continue;
            }
            let result = if !request.retry && commit == failed {
                Err(anyhow::anyhow!(
                    "commit {} already failed; use --retry or push a newer commit",
                    short(&request.commit)
                ))
            } else {
                self.run_deployment(name, queue, &request, &superseded)
                    .await
            };
            if automatic && let Err(error) = &result {
                let _ = self.state.event(
                    "deployment",
                    Some(name),
                    format!("deploy failed: {error:#}"),
                );
            }
            for reply in request.replies {
                let _ = reply.send(
                    result
                        .as_ref()
                        .cloned()
                        .map_err(|error| format!("{error:#}")),
                );
            }
        }
    }

    async fn run_deployment(
        self: &Arc<Self>,
        name: &str,
        queue: &DeployQueue,
        request: &DeployRequest,
        superseded: &watch::Receiver<Option<String>>,
    ) -> Result<DeploymentRecord> {
        let DeployRequest {
            service,
            backend,
            commit,
            trigger,
            ..
        } = request;
        let source = service.source.as_ref().unwrap();
        let id = Uuid::new_v4().to_string();
        let log_path = self
            .paths
            .logs
            .join("deployments")
            .join(name)
            .join(format!("{id}.log"));
        fs::create_dir_all(log_path.parent().unwrap())?;
        let log = Arc::new(StdMutex::new(
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&log_path)?,
        ));
        write_log(
            &log,
            format!(
                "deploy {name} {}@{} ({trigger})",
                source.branch,
                short(commit)
            ),
        )?;
        let started_at = Utc::now();
        let started = Instant::now();
        let commands = BuildCommands {
            runner: &self.runner,
            log: &log,
            superseded,
        };
        let prepared = self.prepare(name, service, commit, &commands).await;
        let superseded_by = {
            let mut work = queue.work.lock().unwrap();
            let sender = work.active.as_mut().unwrap().supersede.take().unwrap();
            sender.borrow().clone()
        };
        let result = match prepared {
            Ok(prepared) if superseded_by.is_none() => {
                // Backend reconcile and restart can invoke blocking system commands.
                let runtime = tokio::runtime::Handle::current();
                let coordinator = self.clone();
                let (name, service, backend, log) = (
                    name.to_owned(),
                    service.clone(),
                    backend.clone(),
                    log.clone(),
                );
                tokio::task::spawn_blocking(move || {
                    runtime.block_on(coordinator.publish(
                        &name,
                        &service,
                        backend.as_ref(),
                        prepared,
                        &log,
                    ))
                })
                .await
                .context("publish worker stopped")
                .and_then(|result| result)
            }
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        };
        let status = if let Some(replacement) = &superseded_by {
            write_log(&log, format!("superseded by {replacement}"))?;
            "superseded"
        } else if let Err(error) = &result {
            write_log(&log, format!("ERROR: {error:#}"))?;
            "failed"
        } else {
            "success"
        };
        let record = DeploymentRecord {
            id,
            service: name.into(),
            branch: source.branch.clone(),
            commit: Some(commit.clone()),
            trigger: trigger.into(),
            started_at,
            finished_at: Utc::now(),
            duration_ms: started.elapsed().as_millis() as u64,
            status: status.into(),
            log_file: log_path.display().to_string(),
            error: result
                .as_ref()
                .err()
                .filter(|_| superseded_by.is_none())
                .map(|e| format!("{e:#}")),
            superseded_by: superseded_by.clone(),
        };
        self.state.update(|state| {
            let svc = state.services.entry(name.into()).or_default();
            svc.deployment.auto = svc
                .auto_deploy_override
                .unwrap_or_else(|| service.deploy.as_ref().map(|d| d.auto).unwrap_or(false));
            svc.deployment.branch = source.branch.clone();
            svc.deployment.remote_commit =
                Some(superseded_by.clone().unwrap_or_else(|| commit.clone()));
            svc.deployment.last_deployment = Some(record.finished_at);
            svc.deployment.status = Some(status.into());
            match status {
                "success" => {
                    svc.deployment.deployed_commit = Some(commit.clone());
                    svc.failed_commit = None;
                }
                "failed" => svc.failed_commit = Some(commit.clone()),
                _ => {}
            }
            svc.deployments.push(record.clone());
        })?;
        self.state.event(
            "deployment",
            Some(name),
            format!("deployment {status} ({})", short(commit)),
        )?;
        if superseded_by.is_some() {
            Ok(record)
        } else {
            result.map(|_| record)
        }
    }

    async fn prepare(
        &self,
        name: &str,
        service: &Service,
        commit: &str,
        commands: &BuildCommands<'_>,
    ) -> Result<PreparedDeployment> {
        let source = service.source.as_ref().unwrap();
        let directory = expand_path(
            service
                .directory
                .as_deref()
                .context("Git-backed service requires directory")?,
        )?;
        commands.check_current()?;
        let git_path = directory.join(".git");
        let log = commands.log.clone();
        tokio::task::spawn_blocking(move || remove_stale_git_locks(&git_path, &log)).await??;
        let restart = service.deploy.as_ref().and_then(|d| d.restart.as_ref());
        let running = match restart {
            Some(DeployRestart::WhenChanged(paths)) => {
                Some(self.running_fingerprint(name, &directory, paths)?)
            }
            _ => None,
        };
        if !directory.join(".git").exists() {
            if directory.exists() && fs::read_dir(&directory)?.next().is_some() {
                bail!(
                    "{} exists and is not an empty Git repository",
                    directory.display()
                );
            }
            if let Some(parent) = directory.parent() {
                fs::create_dir_all(parent)?;
            }
            commands
                .git(
                    &[
                        "clone".into(),
                        "--branch".into(),
                        source.branch.clone(),
                        source.repo.clone(),
                        directory.display().to_string(),
                    ],
                    None,
                    Some(TRANSFER_TIMEOUT),
                )
                .await?;
        }
        // Keep fetch from leaving a detached maintenance process in the checkout.
        commands
            .git(
                &[
                    "fetch".into(),
                    "--no-auto-gc".into(),
                    "origin".into(),
                    source.branch.clone(),
                ],
                Some(&directory),
                Some(TRANSFER_TIMEOUT),
            )
            .await?;
        commands
            .git(
                &["checkout".into(), source.branch.clone()],
                Some(&directory),
                None,
            )
            .await?;
        commands
            .git(
                &["reset".into(), "--hard".into(), commit.into()],
                Some(&directory),
                None,
            )
            .await?;
        if let Some(deploy) = &service.deploy {
            for hook in deploy.before.iter().chain(deploy.build.iter()) {
                commands.hook(hook, &directory).await?;
            }
        }
        Ok(PreparedDeployment { directory, running })
    }

    async fn publish(
        &self,
        name: &str,
        service: &Service,
        backend: &dyn Backend,
        prepared: PreparedDeployment,
        log: &Arc<StdMutex<fs::File>>,
    ) -> Result<()> {
        let PreparedDeployment { directory, running } = prepared;
        let restart = service.deploy.as_ref().and_then(|d| d.restart.as_ref());
        write_log(log, "build/hooks succeeded; reconciling workload")?;
        backend.deploy(name, service).await?;
        let restart_reason = match (restart, &running) {
            (Some(DeployRestart::Always), _) => Some("deploy.restart is always".to_string()),
            (Some(DeployRestart::WhenChanged(paths)), Some(running)) => {
                let built = fingerprint(&directory, paths);
                let changed: Vec<&str> = paths
                    .iter()
                    .filter(|path| running.get(*path) != built.get(*path))
                    .map(String::as_str)
                    .collect();
                if changed.is_empty() {
                    write_log(
                        log,
                        "watched paths match the running code; leaving the process running",
                    )?;
                    None
                } else {
                    Some(format!("changed: {}", changed.join(", ")))
                }
            }
            _ => None,
        };
        if let Some(reason) = restart_reason {
            write_log(log, format!("restarting process ({reason})"))?;
            backend.restart(name, service).await?;
            if let Some(DeployRestart::WhenChanged(paths)) = restart {
                let built = fingerprint(&directory, paths);
                self.state.update(|state| {
                    state
                        .services
                        .entry(name.into())
                        .or_default()
                        .running_fingerprint = Some(built);
                })?;
            }
        }
        if let Some(deploy) = &service.deploy {
            for hook in &deploy.after {
                run_logged(
                    &self.runner,
                    log,
                    "/bin/sh",
                    &["-lc".into(), hook.clone()],
                    Some(&directory),
                )?;
            }
        }
        write_log(log, "deployment succeeded")
    }

    /// The watched-path hashes of the code the process runs. The first
    /// `when-changed` deploy records what is on disk before touching it, so a
    /// deploy that fails after the reset still restarts on retry.
    fn running_fingerprint(
        &self,
        name: &str,
        directory: &Path,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>> {
        if let Some(stored) = self
            .state
            .snapshot()
            .services
            .get(name)
            .and_then(|s| s.running_fingerprint.clone())
        {
            return Ok(stored);
        }
        let current = fingerprint(directory, paths);
        self.state.update(|state| {
            state
                .services
                .entry(name.into())
                .or_default()
                .running_fingerprint = Some(current.clone());
        })?;
        Ok(current)
    }

    pub fn polling_interval(service: &Service) -> Option<std::time::Duration> {
        let deploy = service.deploy.as_ref()?;
        if !deploy.auto {
            return None;
        }
        match deploy.trigger.as_ref() {
            Some(DeployTrigger::Poll { interval }) => crate::config::parse_duration(interval).ok(),
            None => Some(std::time::Duration::from_secs(60)),
            _ => None,
        }
    }
}

/// Hex content hash of each watched file or directory tree that exists.
fn fingerprint(directory: &Path, paths: &[String]) -> BTreeMap<String, String> {
    paths
        .iter()
        .filter_map(|path| {
            let root = directory.join(path);
            fs::symlink_metadata(&root).ok()?;
            let mut hasher = Sha256::new();
            hash_tree(&root, &root, &mut hasher);
            Some((path.clone(), format!("{:x}", hasher.finalize())))
        })
        .collect()
}

fn hash_tree(root: &Path, path: &Path, hasher: &mut Sha256) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    hasher.update(
        path.strip_prefix(root)
            .unwrap_or(path)
            .as_os_str()
            .as_encoded_bytes(),
    );
    if meta.is_dir() {
        if path.file_name().is_some_and(|n| n == ".git") {
            return;
        }
        let mut entries: Vec<_> = fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            hash_tree(root, &entry, hasher);
        }
    } else if meta.is_symlink() {
        hasher.update(
            fs::read_link(path)
                .unwrap_or_default()
                .as_os_str()
                .as_encoded_bytes(),
        );
    } else {
        hasher.update(fs::read(path).unwrap_or_default());
    }
}

/// Time allowed for `git ls-remote`, which only lists refs.
pub const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(60);
/// Time allowed for `git clone` and `git fetch`.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub fn remote_commit(
    runner: &SharedRunner,
    repo: &str,
    branch: &str,
    checkout: Option<&Path>,
) -> Result<String> {
    let output = runner.run_with_timeout(
        "git",
        &[
            "ls-remote".into(),
            repo.into(),
            format!("refs/heads/{branch}"),
        ],
        checkout,
        LS_REMOTE_TIMEOUT,
    )?;
    output
        .stdout
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .with_context(|| format!("{repo} has no branch {branch:?}"))
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}
fn write_log(log: &Arc<StdMutex<fs::File>>, line: impl AsRef<str>) -> Result<()> {
    writeln!(
        log.lock().unwrap(),
        "[{}] {}",
        Utc::now().to_rfc3339(),
        line.as_ref()
    )?;
    Ok(())
}
fn run_logged(
    runner: &SharedRunner,
    log: &Arc<StdMutex<fs::File>>,
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
) -> Result<()> {
    write_log(log, format!("$ {program} {}", args.join(" ")))?;
    let output = runner.run(program, args, cwd)?;
    log_output(log, &output)
}

struct BuildCommands<'a> {
    runner: &'a SharedRunner,
    log: &'a Arc<StdMutex<fs::File>>,
    superseded: &'a watch::Receiver<Option<String>>,
}

impl BuildCommands<'_> {
    async fn git(
        &self,
        args: &[String],
        cwd: Option<&Path>,
        timeout: Option<Duration>,
    ) -> Result<()> {
        // Git must finish its transaction before supersession can take effect.
        self.run("git", args, cwd, timeout, None).await
    }

    async fn hook(&self, hook: &str, cwd: &Path) -> Result<()> {
        self.run(
            "/bin/sh",
            &["-lc".into(), hook.into()],
            Some(cwd),
            None,
            Some(self.superseded),
        )
        .await
    }

    fn check_current(&self) -> Result<()> {
        if self.superseded.borrow().is_some() {
            bail!("deployment superseded");
        }
        Ok(())
    }

    async fn run(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        timeout: Option<Duration>,
        cancellation: Option<&watch::Receiver<Option<String>>>,
    ) -> Result<()> {
        self.check_current()?;
        write_log(self.log, format!("$ {program} {}", args.join(" ")))?;
        let output = self
            .runner
            .clone()
            .run_for_deploy(program, args, cwd, timeout, cancellation)
            .await?;
        log_output(self.log, &output)
    }
}

fn remove_stale_git_locks(git_path: &Path, log: &Arc<StdMutex<fs::File>>) -> Result<()> {
    let Some(git) = open_git_directory(CWD, git_path)
        .with_context(|| format!("open {} for lock cleanup", git_path.display()))?
    else {
        return Ok(());
    };
    for name in [
        "index.lock",
        "HEAD.lock",
        "ORIG_HEAD.lock",
        "FETCH_HEAD.lock",
        "packed-refs.lock",
        "shallow.lock",
        "config.lock",
    ] {
        remove_git_lock(&git, git_path, OsStr::new(name), log)?;
    }
    if let Some(refs) = open_git_directory(&git, "refs")? {
        remove_ref_locks(&refs, &git_path.join("refs"), log)?;
    }
    if let Some(logs) = open_git_directory(&git, "logs")? {
        let logs_path = git_path.join("logs");
        remove_git_lock(&logs, &logs_path, OsStr::new("HEAD.lock"), log)?;
        if let Some(refs) = open_git_directory(&logs, "refs")? {
            remove_ref_locks(&refs, &logs_path.join("refs"), log)?;
        }
    }
    Ok(())
}

// Open .git and each descendant directory without following symlinks.
fn open_git_directory(
    parent: impl AsFd,
    name: impl rustix::path::Arg,
) -> rustix::io::Result<Option<OwnedFd>> {
    match openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(directory) => Ok(Some(directory)),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(error) => Err(error),
    }
}

fn remove_ref_locks(dir: &OwnedFd, path: &Path, log: &Arc<StdMutex<fs::File>>) -> Result<()> {
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let name = OsStr::from_bytes(name);
        if name.as_bytes().ends_with(b".lock") {
            remove_git_lock(dir, path, name, log)?;
        } else if let Some(child) = open_git_directory(dir, name)? {
            remove_ref_locks(&child, &path.join(name), log)?;
        }
    }
    Ok(())
}

fn remove_git_lock(
    dir: &OwnedFd,
    path: &Path,
    name: &OsStr,
    log: &Arc<StdMutex<fs::File>>,
) -> Result<()> {
    let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Ok(()),
        result => result.with_context(|| format!("inspect {}", path.join(name).display()))?,
    };
    if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile {
        unlinkat(dir, name, AtFlags::empty())
            .with_context(|| format!("remove stale Git lock {}", path.join(name).display()))?;
        write_log(
            log,
            format!("removed stale Git lock {}", path.join(name).display()),
        )?;
    }
    Ok(())
}

fn log_output(log: &Arc<StdMutex<fs::File>>, output: &CommandOutput) -> Result<()> {
    if !output.stdout.is_empty() {
        write!(log.lock().unwrap(), "{}", output.stdout)?;
    }
    if !output.stderr.is_empty() {
        write!(log.lock().unwrap(), "{}", output.stderr)?;
    }
    Ok(())
}
