//! Read-only detection of hand-written Git deploy loops that duplicate the
//! built-in `source` + `deploy` support for a registered service.
use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;

use crate::{HostConfig, config::expand_path, model::ServiceType};

const MAX_SCRIPT_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum DeployerHost {
    /// A registered vanityctl process or job whose script is the loop.
    Service { name: String },
    /// A user LaunchAgent outside vanityctl.
    Launchd { label: String, plist: PathBuf },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandRolledDeployer {
    pub host: DeployerHost,
    pub script: Option<PathBuf>,
    /// The registered service this loop redeploys.
    pub target: String,
}

impl HandRolledDeployer {
    pub fn advice(&self) -> String {
        let runner = match &self.host {
            DeployerHost::Service { name } => format!("vanityctl service `{name}`"),
            DeployerHost::Launchd { label, plist } => {
                format!("launchd job `{label}` ({})", plist.display())
            }
        };
        let script = self
            .script
            .as_ref()
            .map(|s| format!(" via {}", s.display()))
            .unwrap_or_default();
        format!(
            "{runner}{script} looks like a hand-written Git deploy loop for `{target}`. vanityctl deploys from Git itself: run `vanityctl deploy init {target} --repo URL` (dry run), then remove the loop.",
            target = self.target
        )
    }
}

struct Candidate {
    host: DeployerHost,
    own_service: Option<String>,
    files: Vec<PathBuf>,
    inline: String,
}

pub fn find_hand_rolled_deployers(
    config: &HostConfig,
    launch_agents: &Path,
) -> Vec<HandRolledDeployer> {
    let mut candidates: Vec<Candidate> = config
        .services
        .iter()
        .filter(|(_, s)| matches!(s.kind, ServiceType::Process | ServiceType::Job))
        .map(|(name, s)| {
            let directory = s.directory.as_deref().and_then(|d| expand_path(d).ok());
            let words: Vec<&str> = s
                .command
                .iter()
                .chain(&s.args)
                .map(String::as_str)
                .collect();
            Candidate {
                host: DeployerHost::Service { name: name.clone() },
                own_service: Some(name.clone()),
                files: script_files(&words, directory.as_deref()),
                inline: words.join(" "),
            }
        })
        .collect();
    candidates.extend(launch_agent_candidates(launch_agents));

    let mut found = Vec::new();
    for candidate in candidates {
        for file in &candidate.files {
            let Some(body) = read_script(file) else {
                continue;
            };
            if let Some(target) = deploy_target(config, &candidate, Some(file), &body) {
                found.push(HandRolledDeployer {
                    host: candidate.host.clone(),
                    script: Some(file.clone()),
                    target,
                });
            }
        }
        if let Some(target) = deploy_target(config, &candidate, None, &candidate.inline) {
            found.push(HandRolledDeployer {
                host: candidate.host.clone(),
                script: None,
                target,
            });
        }
    }
    found
}

fn launch_agent_candidates(root: &Path) -> Vec<Candidate> {
    let Ok(entries) = fs::read_dir(root) else {
        return vec![];
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "plist"))
        .filter_map(|plist| {
            let value = plist::Value::from_file(&plist).ok()?;
            let dict = value.as_dictionary()?;
            let label = dict.get("Label")?.as_string()?.to_owned();
            if label.starts_with("dev.vanityctl.") {
                return None;
            }
            let directory = dict
                .get("WorkingDirectory")
                .and_then(plist::Value::as_string)
                .and_then(|d| expand_path(d).ok());
            let words: Vec<String> = dict
                .get("Program")
                .and_then(plist::Value::as_string)
                .map(str::to_owned)
                .into_iter()
                .chain(
                    dict.get("ProgramArguments")
                        .and_then(plist::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_string().map(str::to_owned)),
                )
                .collect();
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            Some(Candidate {
                host: DeployerHost::Launchd { label, plist },
                own_service: None,
                files: script_files(&words, directory.as_deref()),
                inline: words.join(" "),
            })
        })
        .collect()
}

fn script_files(words: &[&str], directory: Option<&Path>) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = words
        .iter()
        .filter_map(|word| {
            let path = expand_path(word).ok()?;
            let path = match (path.is_absolute(), directory) {
                (true, _) => path,
                (false, Some(dir)) => dir.join(path),
                (false, None) => return None,
            };
            path.is_file().then_some(path)
        })
        .collect();
    files.dedup();
    files
}

fn read_script(path: &Path) -> Option<String> {
    if fs::metadata(path).ok()?.len() > MAX_SCRIPT_BYTES {
        return None;
    }
    String::from_utf8(fs::read(path).ok()?).ok()
}

/// The registered service a deploy-loop body redeploys, if the body is one.
fn deploy_target(
    config: &HostConfig,
    candidate: &Candidate,
    script: Option<&Path>,
    body: &str,
) -> Option<String> {
    if !(syncs_git(body) && acts_on_workload(body)) {
        return None;
    }
    let others = config
        .services
        .iter()
        .filter(|(name, _)| candidate.own_service.as_deref() != Some(name.as_str()));
    if let Some((name, _)) = others.clone().find(|(name, _)| names_service(body, name)) {
        return Some(name.clone());
    }
    // Otherwise the deepest Git checkout that holds the script or that the body
    // names. A broad directory such as the home folder is not a checkout.
    others
        .filter_map(|(name, service)| {
            let directory = service.directory.as_deref()?;
            let expanded = expand_path(directory).ok()?;
            let related = script.is_some_and(|script| script.starts_with(&expanded))
                || mentions_path(body, directory)
                || mentions_path(body, &expanded.to_string_lossy());
            (related && expanded.join(".git").exists())
                .then(|| (expanded.components().count(), name))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, name)| name.clone())
}

fn syncs_git(body: &str) -> bool {
    body.lines().any(|line| {
        line.contains("git ")
            && (line.contains(" fetch")
                || line.contains(" pull")
                || (line.contains(" reset") && line.contains("--hard"))
                || line.contains("merge --ff-only"))
    })
}

fn acts_on_workload(body: &str) -> bool {
    const ACTIONS: [&str; 9] = [
        "vanityctl restart",
        "vanityctl up",
        "launchctl kickstart",
        "launchctl bootout",
        "docker compose",
        "docker-compose",
        "docker restart",
        "pm2 restart",
        "systemctl restart",
    ];
    ACTIONS.iter().any(|action| body.contains(action))
}

/// Whether `body` names `path` itself or something inside it, not a sibling
/// that merely shares a prefix (`~/apps/site` versus `~/apps/site-admin`).
fn mentions_path(body: &str, path: &str) -> bool {
    let path = path.trim_end_matches('/');
    !path.is_empty()
        && body.match_indices(path).any(|(at, m)| {
            body[at + m.len()..]
                .chars()
                .next()
                .is_none_or(|c| matches!(c, '/' | '"' | '\'' | ';' | ')') || c.is_whitespace())
        })
}

fn names_service(body: &str, name: &str) -> bool {
    ["vanityctl restart ", "vanityctl up ", "vanityctl start "]
        .iter()
        .any(|verb| {
            body.match_indices(&format!("{verb}{name}")).any(|(at, m)| {
                body[at + m.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            })
        })
}
