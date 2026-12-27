use std::{
    future::pending,
    io::Read,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use tokio::{io::AsyncReadExt, sync::watch};

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

#[async_trait]
pub trait CommandRunner: Send + Sync + 'static {
    fn run(&self, program: &str, args: &[String], cwd: Option<&Path>) -> Result<CommandOutput>;

    /// Like `run`, but gives up after `timeout`. Use it for network calls that
    /// can wait forever, such as a Git credential helper behind a keychain prompt.
    fn run_with_timeout(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        _timeout: Duration,
    ) -> Result<CommandOutput> {
        self.run(program, args, cwd)
    }

    async fn run_for_deploy(
        self: Arc<Self>,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        timeout: Option<Duration>,
        _superseded: Option<&watch::Receiver<Option<String>>>,
    ) -> Result<CommandOutput> {
        let (program, args, cwd) = (program.to_owned(), args.to_vec(), cwd.map(Path::to_owned));
        tokio::task::spawn_blocking(move || match timeout {
            Some(timeout) => self.run_with_timeout(&program, &args, cwd.as_deref(), timeout),
            None => self.run(&program, &args, cwd.as_deref()),
        })
        .await?
    }
}

#[derive(Default)]
pub struct SystemRunner;

#[async_trait]
impl CommandRunner for SystemRunner {
    fn run(&self, program: &str, args: &[String], cwd: Option<&Path>) -> Result<CommandOutput> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let output = command.output().with_context(|| format!("run {program}"))?;
        let result = CommandOutput {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            code: output.status.code().unwrap_or(-1),
        };
        if !output.status.success() {
            bail!(
                "{} {} failed ({}): {}",
                program,
                args.join(" "),
                result.code,
                result.stderr.trim()
            );
        }
        Ok(result)
    }

    fn run_with_timeout(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Own process group, so a timeout also kills helpers git started.
            .process_group(0);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn().with_context(|| format!("run {program}"))?;
        let stdout = read_in_background(child.stdout.take());
        let stderr = read_in_background(child.stderr.take());
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                child.wait().ok();
                bail!(
                    "{} {} timed out after {}s",
                    program,
                    args.join(" "),
                    timeout.as_secs()
                );
            }
            thread::sleep(Duration::from_millis(50));
        };
        let result = CommandOutput {
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
            code: status.code().unwrap_or(-1),
        };
        if !status.success() {
            bail!(
                "{} {} failed ({}): {}",
                program,
                args.join(" "),
                result.code,
                result.stderr.trim()
            );
        }
        Ok(result)
    }

    async fn run_for_deploy(
        self: Arc<Self>,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        timeout: Option<Duration>,
        superseded: Option<&watch::Receiver<Option<String>>>,
    ) -> Result<CommandOutput> {
        let mut superseded = superseded.cloned();
        if superseded
            .as_ref()
            .is_some_and(|signal| signal.borrow().is_some())
        {
            bail!("deployment superseded");
        }
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn().with_context(|| format!("run {program}"))?;
        let group = child.id().unwrap() as libc::pid_t;
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let output = async {
            // Keep the group leader unreaped while descendants still hold a pipe.
            tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))?;
            child.wait().await
        };
        let deadline = async {
            match timeout {
                Some(timeout) => tokio::time::sleep(timeout).await,
                None => pending().await,
            }
        };
        let cancellation = async {
            match &mut superseded {
                Some(signal) => {
                    let _ = signal.wait_for(Option::is_some).await;
                }
                None => pending().await,
            }
        };
        let interrupted = tokio::select! {
            biased;
            _ = cancellation => anyhow!("deployment superseded"),
            _ = deadline => anyhow!(
                "{} {} timed out after {}s",
                program, args.join(" "), timeout.unwrap().as_secs()
            ),
            result = output => match result {
                Ok(status) => {
                    let output = CommandOutput {
                        stdout: String::from_utf8_lossy(&out).into_owned(),
                        stderr: String::from_utf8_lossy(&err).into_owned(),
                        code: status.code().unwrap_or(-1),
                    };
                    if !status.success() {
                        bail!("{} {} failed ({}): {}", program, args.join(" "), output.code, output.stderr.trim());
                    }
                    return Ok(output);
                }
                Err(error) => anyhow!(error).context(format!("run {program}")),
            },
        };
        // Give Git a chance to remove lockfiles and incomplete clones. Kill
        // the whole group even if the leader exited or a child ignored TERM.
        unsafe { libc::killpg(group, libc::SIGTERM) };
        tokio::time::sleep(Duration::from_millis(100)).await;
        unsafe { libc::killpg(group, libc::SIGKILL) };
        child.wait().await.context("reap interrupted command")?;
        Err(interrupted)
    }
}

fn read_in_background(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(mut pipe) = pipe {
            pipe.read_to_end(&mut text).ok();
        }
        String::from_utf8_lossy(&text).into_owned()
    })
}

#[derive(Default)]
pub struct RecordingRunner {
    pub calls: Mutex<Vec<(String, Vec<String>)>>,
    pub response: Mutex<Option<CommandOutput>>,
}

impl CommandRunner for RecordingRunner {
    fn run(&self, program: &str, args: &[String], _cwd: Option<&Path>) -> Result<CommandOutput> {
        self.calls
            .lock()
            .unwrap()
            .push((program.into(), args.to_vec()));
        Ok(self
            .response
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(CommandOutput {
                stdout: String::new(),
                stderr: String::new(),
                code: 0,
            }))
    }
}

pub type SharedRunner = Arc<dyn CommandRunner>;
