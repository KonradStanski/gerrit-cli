mod repos;
mod selector;

use std::collections::BTreeMap;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc,
};

use anyhow::{bail, Context, Result};

pub fn run(
    instance: &str,
    directory: &Path,
    filter: &str,
    jobs: u8,
    port: Option<u16>,
) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("Run gerrit sync in an interactive terminal to select repositories.");
    }
    let endpoint = repos::Endpoint::parse(instance, crate::config::resolve_username().ok(), port)?;
    println!("Fetching repositories from {}...", endpoint.address());
    let projects = endpoint.list_projects()?;
    if projects.is_empty() {
        println!("No repositories found.");
        return Ok(());
    }
    let selected = selector::select(projects, filter, directory)?;
    if selected.is_empty() {
        println!("No repositories selected.");
        return Ok(());
    }
    let tasks = repos::plan(&selected, directory, &endpoint)?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("Could not create {}", directory.display()))?;
    println!(
        "Syncing {} repositories with up to {jobs} workers...",
        tasks.len()
    );
    let mut failures = 0;
    sync_tasks(
        &tasks,
        jobs as usize,
        |completed, task, result| match result {
            Ok(status) => println!(
                "[{completed}/{}] {status}: {} -> {}",
                tasks.len(),
                task.project,
                task.directory.display()
            ),
            Err(error) => {
                failures += 1;
                eprintln!(
                    "[{completed}/{}] FAILED: {}\n{error:#}",
                    tasks.len(),
                    task.project
                );
            }
        },
    );
    println!(
        "Done: {} succeeded, {failures} failed.",
        tasks.len() - failures
    );
    if failures != 0 {
        bail!("{failures} repositories failed to sync");
    }
    Ok(())
}

fn sync_tasks(
    tasks: &[repos::Task],
    jobs: usize,
    mut progress: impl FnMut(usize, &repos::Task, Result<&'static str>),
) {
    // A project can also be a namespace for another project. Finish selected
    // ancestors first so a child cannot create a parent's clone directory.
    let mut levels: BTreeMap<usize, Vec<&repos::Task>> = BTreeMap::new();
    for task in tasks {
        levels
            .entry(task.project.split('/').count())
            .or_default()
            .push(task);
    }
    let mut completed = 0;
    for level in levels.values() {
        parallel(
            level,
            jobs,
            |task| repos::sync(task),
            |_, task, result| {
                completed += 1;
                progress(completed, task, result);
            },
        );
    }
}

fn parallel<T: Sync, R: Send>(
    tasks: &[T],
    jobs: usize,
    work: impl Fn(&T) -> R + Sync,
    mut progress: impl FnMut(usize, &T, R),
) {
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(tasks.len()) {
            let sender = sender.clone();
            let (next, work) = (&next, &work);
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(task) = tasks.get(index) else { break };
                if sender.send((index, work(task))).is_err() {
                    break;
                }
            });
        }
        drop(sender);
        for (completed, (index, result)) in receiver.into_iter().enumerate() {
            progress(completed + 1, &tasks[index], result);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn parses_instance_directory_and_standard_url_flag() {
        for args in [
            vec!["gerrit", "sync", "ssh://review.example:29400", "/tmp/repos"],
            vec![
                "gerrit",
                "--url",
                "https://review.example",
                "sync",
                "-d",
                "/tmp/repos",
            ],
            vec![
                "gerrit",
                "sync",
                "--url",
                "https://review.example",
                "--output",
                "/tmp/repos",
            ],
        ] {
            assert!(matches!(
                Cli::try_parse_from(args).unwrap().command,
                Commands::Sync { .. }
            ));
        }
        assert!(Cli::try_parse_from(["gerrit", "sync", "--jobs", "0"]).is_err());
        assert!(Cli::try_parse_from(["gerrit", "sync", "host", "--url", "https://other"]).is_err());
        assert!(
            Cli::try_parse_from(["gerrit", "sync", "host", "folder", "-d", "another"]).is_err()
        );
    }

    #[test]
    fn workers_run_concurrently_and_continue_after_failure() {
        let barrier = std::sync::Barrier::new(2);
        let mut results = Vec::new();
        parallel(
            &[0, 1, 2],
            2,
            |index| {
                if *index < 2 {
                    barrier.wait();
                }
                if *index == 1 {
                    Err("rejected")
                } else {
                    Ok(*index)
                }
            },
            |_, _, result| results.push(result),
        );
        assert_eq!(results.len(), 3);
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 2);
    }
}
