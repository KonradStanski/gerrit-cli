use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use url::Url;

pub struct Endpoint {
    host: String,
    username: Option<String>,
    port: u16,
}

impl Endpoint {
    pub fn parse(instance: &str, username: Option<String>, port: Option<u16>) -> Result<Self> {
        let instance = if instance.contains("://") {
            instance.to_string()
        } else {
            format!("ssh://{instance}")
        };
        let url = Url::parse(&instance).context("Invalid Gerrit instance")?;
        if !matches!(url.scheme(), "ssh" | "https" | "http") {
            bail!("Use a Gerrit hostname, HTTPS URL, or SSH URL");
        }
        let host = url
            .host_str()
            .context("Gerrit instance needs a hostname")?
            .to_string();
        if host.starts_with('-') {
            bail!("Invalid SSH hostname");
        }
        let username = if url.username().is_empty() {
            username
        } else {
            Some(url.username().to_string())
        };
        let port = port
            .or_else(|| (url.scheme() == "ssh").then(|| url.port()).flatten())
            .unwrap_or(29418);
        Ok(Self {
            host,
            username,
            port,
        })
    }

    pub fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    fn clone_url(&self, project: &str) -> String {
        let username = self
            .username
            .as_ref()
            .map(|user| format!("{user}@"))
            .unwrap_or_default();
        format!("ssh://{username}{}:{}/{project}", self.host, self.port)
    }

    pub fn list_projects(&self) -> Result<Vec<String>> {
        let mut command = Command::new("ssh");
        command.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=15",
            "-p",
            &self.port.to_string(),
        ]);
        if let Some(username) = &self.username {
            command.args(["-l", username]);
        }
        let output = command
            .args([&self.host, "gerrit", "ls-projects"])
            .stdin(Stdio::null())
            .output()
            .context("Could not run Gerrit SSH query")?;
        if !output.status.success() {
            bail!(
                "Gerrit repository listing failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let mut projects: Vec<_> = String::from_utf8(output.stdout)?
            .lines()
            .map(str::to_string)
            .collect();
        projects.sort_by_key(|name| name.to_lowercase());
        projects.dedup();
        for project in &projects {
            validate_name(project)?;
        }
        Ok(projects)
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.contains('\\')
        || name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || Path::new(name)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("Invalid repository name: {name:?}");
    }
    Ok(())
}

pub struct Task {
    pub project: String,
    pub directory: PathBuf,
    url: String,
}

fn same_repository(actual: &str, expected: &str) -> bool {
    let normalize = |value: &str| {
        let value = value.trim_end_matches('/');
        value.strip_suffix(".git").unwrap_or(value).to_string()
    };
    match (Url::parse(actual), Url::parse(expected)) {
        (Ok(actual), Ok(expected)) if actual.scheme() == "ssh" && expected.scheme() == "ssh" => {
            actual.host_str() == expected.host_str()
                && actual.port().unwrap_or(22) == expected.port().unwrap_or(22)
                && normalize(actual.path()) == normalize(expected.path())
        }
        _ => normalize(actual) == normalize(expected),
    }
}

fn matches_origin(directory: &Path, expected: &str) -> bool {
    directory.join(".git").exists()
        && git(Some(directory), &["config", "--get", "remote.origin.url"])
            .map(|actual| same_repository(&actual, expected))
            .unwrap_or(false)
}

pub fn plan(projects: &[String], root: &Path, endpoint: &Endpoint) -> Result<Vec<Task>> {
    let mut claimed = HashSet::new();
    projects.iter().map(|project| {
        validate_name(project)?;
        let url = endpoint.clone_url(project);
        let directory = root.join(project);
        if !claimed.insert(directory.clone()) {
            bail!("Multiple selected projects map to {}. Select them separately with different --directory values.", directory.display());
        }
        Ok(Task { project: project.clone(), directory, url })
    }).collect()
}

fn run_git(command: &mut Command) -> Result<String> {
    command.stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        command.env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o ConnectTimeout=15",
        );
    }
    let output = command.output().context("Could not execute git")?;
    if !output.status.success() {
        let error = if output.stderr.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        let text = String::from_utf8_lossy(error);
        let mut tail: Vec<_> = text.chars().rev().take(4000).collect();
        tail.reverse();
        bail!("{}", tail.into_iter().collect::<String>().trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git(directory: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command.args(args);
    if let Some(directory) = directory {
        command.current_dir(directory);
    }
    run_git(&mut command)
}

pub fn sync(task: &Task) -> Result<&'static str> {
    let directory = Some(task.directory.as_path());
    if task.directory.exists() {
        if !matches_origin(&task.directory, &task.url) {
            bail!(
                "{} already exists with a different origin",
                task.directory.display()
            );
        }
        git(directory, &["pull", "--ff-only"])?;
        return Ok("updated");
    }
    if let Some(parent) = task.directory.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Could not create {}", parent.display()))?;
    }
    run_git(
        Command::new("git")
            .args(["clone", "--", &task.url])
            .arg(&task.directory),
    )?;
    if git(directory, &["rev-parse", "--verify", "HEAD"]).is_err() {
        let branches = git(
            directory,
            &[
                "for-each-ref",
                "--format=%(refname:strip=3)",
                "refs/remotes/origin/",
            ],
        )?;
        let branches: Vec<_> = branches.lines().filter(|name| *name != "HEAD").collect();
        if let [branch] = branches.as_slice() {
            git(
                directory,
                &[
                    "switch",
                    "--track",
                    "-c",
                    branch,
                    &format!("origin/{branch}"),
                ],
            )?;
        } else if !branches.is_empty() {
            return Ok("cloned (remote default missing; choose a branch)");
        }
    }
    Ok("cloned")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_instances_and_preserves_custom_ssh_ports() {
        let endpoint = Endpoint::parse("user@review.example:29400", None, None).unwrap();
        assert_eq!(
            endpoint.clone_url("team/repo"),
            "ssh://user@review.example:29400/team/repo"
        );
        let endpoint = Endpoint::parse(
            "https://review.example:8443/gerrit",
            Some("user".into()),
            None,
        )
        .unwrap();
        assert_eq!(endpoint.port, 29418);
        assert_eq!(
            Endpoint::parse("ssh://review.example:29400", None, Some(22))
                .unwrap()
                .port,
            22
        );
        assert!(Endpoint::parse("-option", None, None).is_err());
    }

    #[test]
    fn origins_allow_username_variants_but_not_other_projects_or_ports() {
        assert!(same_repository(
            "ssh://review.example:29418/team/repo",
            "ssh://user@review.example:29418/team/repo.git"
        ));
        assert!(!same_repository(
            "ssh://review.example:29418/other",
            "ssh://user@review.example:29418/team/repo"
        ));
        assert!(!same_repository(
            "ssh://review.example:29400/team/repo",
            "ssh://review.example:29418/team/repo"
        ));
    }

    struct Fixture {
        root: PathBuf,
        remote: PathBuf,
        seed: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT_FIXTURE: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let sequence = NEXT_FIXTURE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let id = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "gerrit-sync-{}-{id}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir(&root).unwrap();
            let fixture = Self {
                remote: root.join("remote"),
                seed: root.join("seed"),
                root,
            };
            git(
                None,
                &[
                    "init",
                    "--bare",
                    "--initial-branch=main",
                    "--template=",
                    fixture.remote.to_str().unwrap(),
                ],
            )
            .unwrap();
            git(
                None,
                &[
                    "clone",
                    fixture.remote.to_str().unwrap(),
                    fixture.seed.to_str().unwrap(),
                ],
            )
            .unwrap();
            fixture.commit("original");
            fixture
        }

        fn commit(&self, content: &str) {
            std::fs::write(self.seed.join("README"), content).unwrap();
            git(Some(&self.seed), &["add", "README"]).unwrap();
            git(
                Some(&self.seed),
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-m",
                    "Update",
                ],
            )
            .unwrap();
            git(Some(&self.seed), &["push", "origin", "main"]).unwrap();
        }

        fn task(&self) -> Task {
            Task {
                project: "team/repo".into(),
                directory: self.root.join("checkout"),
                url: Url::from_file_path(&self.remote).unwrap().to_string(),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn clones_then_fast_forwards() {
        let fixture = Fixture::new();
        let task = fixture.task();
        assert_eq!(sync(&task).unwrap(), "cloned");
        fixture.commit("upstream");
        assert_eq!(sync(&task).unwrap(), "updated");
        assert_eq!(
            std::fs::read_to_string(task.directory.join("README")).unwrap(),
            "upstream"
        );
    }

    #[test]
    fn rejects_conflicting_local_edits_and_mismatched_origins() {
        let fixture = Fixture::new();
        let task = fixture.task();
        sync(&task).unwrap();
        std::fs::write(task.directory.join("README"), "local work").unwrap();
        fixture.commit("upstream");
        assert!(sync(&task).is_err());
        assert_eq!(
            std::fs::read_to_string(task.directory.join("README")).unwrap(),
            "local work"
        );
        git(
            Some(&task.directory),
            &["remote", "set-url", "origin", "file:///different"],
        )
        .unwrap();
        assert!(sync(&task)
            .unwrap_err()
            .to_string()
            .contains("different origin"));
    }

    #[test]
    fn rejects_divergence_without_losing_local_commits() {
        let fixture = Fixture::new();
        let task = fixture.task();
        sync(&task).unwrap();
        git(
            Some(&task.directory),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "Local work",
            ],
        )
        .unwrap();
        let before = git(Some(&task.directory), &["rev-parse", "HEAD"]).unwrap();
        fixture.commit("upstream");
        assert!(sync(&task).is_err());
        assert_eq!(
            git(Some(&task.directory), &["rev-parse", "HEAD"]).unwrap(),
            before
        );
    }

    #[test]
    fn recovers_a_single_branch_with_missing_remote_head() {
        let fixture = Fixture::new();
        git(
            Some(&fixture.remote),
            &["symbolic-ref", "HEAD", "refs/heads/missing"],
        )
        .unwrap();
        let task = fixture.task();
        sync(&task).unwrap();
        assert_eq!(
            git(Some(&task.directory), &["branch", "--show-current"]).unwrap(),
            "main"
        );
    }

    #[test]
    fn preserves_full_paths_even_when_flat_clones_exist() {
        let fixture = Fixture::new();
        let endpoint = Endpoint::parse("review.example", None, None).unwrap();
        let projects = vec![
            "team/repo".into(),
            "other/repo".into(),
            "deep/team/repo".into(),
        ];
        let tasks = plan(&projects, &fixture.root, &endpoint).unwrap();
        assert_ne!(tasks[0].directory, tasks[1].directory);
        assert_eq!(tasks[0].directory, fixture.root.join("team/repo"));
        assert_eq!(tasks[1].directory, fixture.root.join("other/repo"));
        assert_eq!(tasks[2].directory, fixture.root.join("deep/team/repo"));
        git(
            None,
            &[
                "init",
                "--template=",
                fixture.root.join("repo").to_str().unwrap(),
            ],
        )
        .unwrap();
        git(
            Some(&fixture.root.join("repo")),
            &[
                "remote",
                "add",
                "origin",
                "ssh://review.example:29418/team/repo",
            ],
        )
        .unwrap();
        assert_eq!(
            plan(&projects, &fixture.root, &endpoint).unwrap()[0].directory,
            fixture.root.join("team/repo")
        );
        assert!(plan(&["../escape".into()], &fixture.root, &endpoint).is_err());
        assert!(plan(&["team/../escape".into()], &fixture.root, &endpoint).is_err());
        assert!(plan(&["/absolute".into()], &fixture.root, &endpoint).is_err());
    }

    #[test]
    fn clones_into_multiple_namespace_directories() {
        let fixture = Fixture::new();
        let mut task = fixture.task();
        task.directory = fixture.root.join("output/deep/team/repo");
        assert_eq!(sync(&task).unwrap(), "cloned");
        assert!(task.directory.join(".git").is_dir());
        assert_eq!(
            std::fs::read_to_string(task.directory.join("README")).unwrap(),
            "original"
        );
        assert_eq!(sync(&task).unwrap(), "updated");
    }

    #[test]
    fn parallel_sync_finishes_parent_repositories_before_children() {
        let fixture = Fixture::new();
        let mut parent = fixture.task();
        parent.project = "parent".into();
        parent.directory = fixture.root.join("output/parent");
        let mut child = fixture.task();
        child.project = "parent/child".into();
        child.directory = parent.directory.join("child");
        let tasks = vec![child, parent];
        let mut completed = Vec::new();
        super::super::sync_tasks(&tasks, 2, |_, task, result| {
            assert_eq!(result.unwrap(), "cloned");
            completed.push(task.project.clone());
        });
        assert_eq!(completed, vec!["parent", "parent/child"]);
        assert!(tasks[0].directory.join(".git").is_dir());
        assert!(tasks[1].directory.join(".git").is_dir());
    }
}
