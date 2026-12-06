use std::{collections::BTreeMap, process::ExitCode, time::Duration};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use futures_util::StreamExt;
use nixbot_tui::{
    actions::{Action, Target, Verb},
    api::{Client, EffectEvent, LogEvent, Outcome, RepoRef, Status},
    cli::{
        build_number_for_commit, git_head_sha, git_origin_remote, parse_repo_arg,
        repo_remote_host_path, resolve_attr, resolve_effect,
    },
    config,
    format::{BuildTiming, duration_between, queue_note, short_sha},
};

#[derive(Parser)]
#[command(name = "nbo", version, about = "CLI for the nixbot CI server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show resolved server and authentication status
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Inspect configured repositories
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
    },
    /// Inspect and control builds
    Build {
        #[command(subcommand)]
        command: BuildCommand,
    },
    /// Show builds currently running or waiting across all repos
    Queue(QueueArgs),
    /// Inspect flake attributes across builds
    Attr {
        #[command(subcommand)]
        command: AttrCommand,
    },
    /// Pull-request actions
    Pr {
        #[command(subcommand)]
        command: PrCommand,
    },
    /// Fetch build, attribute, or effect logs
    Log(LogArgs),
    /// Trigger scheduled (onSchedule) effects
    Schedule {
        #[command(subcommand)]
        command: ScheduleCommand,
    },
}

#[derive(Args)]
struct QueueArgs {
    /// Print raw JSON
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum AttrCommand {
    /// Show pass/fail history of one attribute across builds (newest first)
    History(AttrHistoryArgs),
}

#[derive(Args)]
struct AttrHistoryArgs {
    /// Full attribute name, e.g. checks.x86_64-linux.treefmt
    attr: String,
    #[command(flatten)]
    repo: RepoOpt,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum PrCommand {
    /// Approve CI for a pull request waiting on the contributor gate
    Approve(PrApproveArgs),
}

#[derive(Args)]
struct PrApproveArgs {
    /// Pull request number
    number: u64,
    #[command(flatten)]
    repo: RepoOpt,
}

#[derive(Subcommand)]
enum ScheduleCommand {
    /// Start an onSchedule effect now, as its schedule would (repo admin)
    Run(ScheduleRunArgs),
}

#[derive(Args)]
struct ScheduleRunArgs {
    /// Schedule name: the key under herculesCI.onSchedule, e.g. flake-update
    schedule: String,
    /// Effect name within the schedule, e.g. update
    effect: String,
    #[command(flatten)]
    repo: RepoOpt,
    /// Follow the run's log until it finishes; exit 1 if it fails
    #[arg(short, long)]
    follow: bool,
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Print the active server URL and whether a token is configured
    Status,
}

#[derive(Subcommand)]
enum RepoCommand {
    /// List configured repositories
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum BuildCommand {
    /// List builds for a repository
    List(BuildListArgs),
    /// Show build status, failed attributes, and effects
    View(BuildViewArgs),
    /// Watch a build (or specific attributes) until completion
    Watch(BuildWatchArgs),
    /// Restart a build, specific attributes, or effects
    Restart(BuildControlArgs),
    /// Cancel a build, specific attributes, or effects
    Cancel(BuildControlArgs),
}

#[derive(Args)]
struct RepoOpt {
    /// Repository ([forge/]owner/name); inferred from git origin by default
    #[arg(short = 'R', long = "repo")]
    repo: Option<String>,
}

#[derive(Args)]
struct BuildListArgs {
    #[command(flatten)]
    repo: RepoOpt,
    #[arg(long)]
    branch: Option<String>,
    #[arg(long)]
    status: Option<String>,
    #[arg(long, default_value_t = 1)]
    page: u32,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct BuildViewArgs {
    /// Build number (defaults to current HEAD commit's build)
    number: Option<u64>,
    #[command(flatten)]
    repo: RepoOpt,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct BuildWatchArgs {
    /// Build number (defaults to current HEAD commit's build)
    number: Option<u64>,
    #[command(flatten)]
    repo: RepoOpt,
    /// Watch only matching attribute(s) (repeatable, substring ok)
    #[arg(long = "attr")]
    attrs: Vec<String>,
}

#[derive(Args)]
struct BuildControlArgs {
    /// Build number (defaults to current HEAD commit's build)
    number: Option<u64>,
    #[command(flatten)]
    repo: RepoOpt,
    /// Target specific attribute(s) (repeatable, substring ok)
    #[arg(long = "attr")]
    attrs: Vec<String>,
    /// Target all effects of the build
    #[arg(long)]
    effects: bool,
    /// Target specific effect(s) (repeatable, substring ok)
    #[arg(long = "effect")]
    effect: Vec<String>,
}

#[derive(Args)]
struct LogArgs {
    /// Build number (defaults to current HEAD commit's build)
    number: Option<u64>,
    /// Attribute name (exact or unambiguous substring)
    attr: Option<String>,
    #[command(flatten)]
    repo: RepoOpt,
    /// Number of trailing lines to fetch
    #[arg(long, default_value_t = 200)]
    tail: u32,
    /// Follow live output until completion
    #[arg(short, long)]
    follow: bool,
    /// Show log for a named effect of the build
    #[arg(long)]
    effect: Option<String>,
    /// Show log for an effect run by ID
    #[arg(long)]
    effect_run: Option<u64>,
}

fn status_icon(status: &Status) -> &'static str {
    match status.outcome() {
        Outcome::Succeeded => "✓",
        Outcome::Failed | Outcome::Cancelled => "✗",
        Outcome::Running => "⏵",
        Outcome::Queued => "·",
    }
}

fn resolve_client_and_repo(repo_opt: &RepoOpt) -> Result<(Client, Option<RepoRef>)> {
    let origin = git_origin_remote();
    let explicit_repo = repo_opt.repo.as_deref().map(parse_repo_arg).transpose()?;
    let repo_remote = explicit_repo.as_ref().map(repo_remote_host_path);
    let origin_remote = origin.as_ref().map(|(_, r)| r.as_str());
    let host = config::load_for_cli(repo_remote.as_deref(), origin_remote)?;
    let client = Client::new(&host.url, host.token)?;
    let repo = explicit_repo.or_else(|| origin.map(|(r, _)| r));
    Ok((client, repo))
}

fn require_repo(repo: Option<RepoRef>) -> Result<RepoRef> {
    repo.context("could not infer repository from git origin; pass -R [forge/]owner/name")
}

async fn resolve_build_number(client: &Client, repo: &RepoRef, number: Option<u64>) -> Result<u64> {
    if let Some(n) = number {
        return Ok(n);
    }
    let sha = git_head_sha()
        .context("no build number given and could not read git HEAD; pass a build number")?;
    build_number_for_commit(client, repo, &sha).await
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Command::Auth {
            command: AuthCommand::Status,
        } => {
            let origin = git_origin_remote();
            let origin_remote = origin.as_ref().map(|(_, r)| r.as_str());
            let host = config::load_for_cli(None, origin_remote)?;
            println!("server: {}", host.url);
            println!(
                "token:  {}",
                if host.token.is_some() {
                    "configured"
                } else {
                    "none"
                }
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Repo {
            command: RepoCommand::List { json },
        } => {
            let (client, _) = resolve_client_and_repo(&RepoOpt { repo: None })?;
            if json {
                let raw = client.repos_raw().await?;
                println!("{}", serde_json::to_string_pretty(&raw)?);
            } else {
                for r in client.repos().await? {
                    let state = if r.is_enabled { "enabled" } else { "disabled" };
                    println!("{}/{}/{}  {state}", r.repo.forge, r.repo.owner, r.repo.name);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Build { command } => match command {
            BuildCommand::List(args) => cmd_build_list(args).await,
            BuildCommand::View(args) => cmd_build_view(args).await,
            BuildCommand::Watch(args) => cmd_build_watch(args).await,
            BuildCommand::Restart(args) => cmd_build_control(Verb::Restart, args).await,
            BuildCommand::Cancel(args) => cmd_build_control(Verb::Cancel, args).await,
        },
        Command::Queue(args) => cmd_queue(args).await,
        Command::Attr {
            command: AttrCommand::History(args),
        } => cmd_attr_history(args).await,
        Command::Pr {
            command: PrCommand::Approve(args),
        } => cmd_pr_approve(args).await,
        Command::Log(args) => cmd_log(args).await,
        Command::Schedule {
            command: ScheduleCommand::Run(args),
        } => cmd_schedule_run(args).await,
    }
}

async fn cmd_queue(args: QueueArgs) -> Result<ExitCode> {
    let (client, _) = resolve_client_and_repo(&RepoOpt { repo: None })?;
    if args.json {
        let raw = client.queue_raw().await?;
        println!("{}", serde_json::to_string_pretty(&raw)?);
        return Ok(ExitCode::SUCCESS);
    }
    for entry in client.queue().await? {
        let b = &entry.build;
        let icon = status_icon(&b.status);
        let label = b.status.label();
        let repo = entry.repo();
        let pr = b.pr_number.map(|n| format!("#{n}")).unwrap_or_default();
        let sha = short_sha(&b.commit_sha);
        let note = queue_note(b)
            .or_else(|| entry.queue_position.map(|p| format!("pos {p}")))
            .map(|n| format!("  ({n})"))
            .unwrap_or_default();
        let line = format!(
            "{repo}  #{:<4} {icon} {:<10} {:<12} {:<6} {sha}{note}\n",
            b.number, label, b.branch, pr
        );
        if !write_stdout(&line) {
            return Ok(ExitCode::SUCCESS);
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_attr_history(args: AttrHistoryArgs) -> Result<ExitCode> {
    let (client, repo) = resolve_client_and_repo(&args.repo)?;
    let repo = require_repo(repo)?;
    if args.json {
        let raw = client.attribute_history_raw(&repo, &args.attr).await?;
        println!("{}", serde_json::to_string_pretty(&raw)?);
        return Ok(ExitCode::SUCCESS);
    }
    let entries = client.attribute_history(&repo, &args.attr).await?;
    if entries.is_empty() {
        eprintln!("no history for {:?} in {repo}", args.attr);
        return Ok(ExitCode::SUCCESS);
    }
    let now = jiff::Timestamp::now();
    for h in entries.into_iter().take(args.limit.unwrap_or(usize::MAX)) {
        let icon = status_icon(&h.attribute.status);
        let label = h.attribute.status.label();
        let sha = short_sha(&h.commit_sha);
        let dur = duration_between(h.attribute.started_at, h.attribute.finished_at, now)
            .unwrap_or_default();
        let line = format!(
            "{:<4} {icon} {:<17} {:<12}  {sha}  {:>7}  {}\n",
            h.build_number, label, h.branch, dur, h.build_created_at
        );
        if !write_stdout(&line) {
            return Ok(ExitCode::SUCCESS);
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_pr_approve(args: PrApproveArgs) -> Result<ExitCode> {
    let (client, repo) = resolve_client_and_repo(&args.repo)?;
    let repo = require_repo(repo)?;
    let res = client.approve_pr(&repo, args.number).await?;
    println!("approved PR #{} on {repo}", res.pr_number);
    Ok(ExitCode::SUCCESS)
}

async fn cmd_build_list(args: BuildListArgs) -> Result<ExitCode> {
    let (client, repo) = resolve_client_and_repo(&args.repo)?;
    let repo = require_repo(repo)?;
    if args.json {
        let raw = client
            .builds_raw(
                &repo,
                args.page,
                args.branch.as_deref(),
                args.status.as_deref(),
            )
            .await?;
        println!("{}", serde_json::to_string_pretty(&raw)?);
        return Ok(ExitCode::SUCCESS);
    }
    let page = client
        .builds_filtered(
            &repo,
            args.page,
            args.branch.as_deref(),
            args.status.as_deref(),
        )
        .await?;
    let now = jiff::Timestamp::now();
    let iter = page
        .items
        .into_iter()
        .take(args.limit.unwrap_or(usize::MAX));
    for b in iter {
        let icon = status_icon(&b.status);
        let label = b.status.label();
        let pr = b
            .pr_number
            .map(|n| format!("{n:>4}"))
            .unwrap_or_else(|| "    ".to_owned());
        let sha: String = b.commit_sha.chars().take(12).collect();
        let dur = BuildTiming::of(&b, &[], &[]).total_text(now);
        let line = format!(
            "{:<4} {icon} {:<10} {:<12} {pr}  {sha}  {:>7}  {}\n",
            b.number, label, b.branch, dur, b.created_at
        );
        if !write_stdout(&line) {
            return Ok(ExitCode::SUCCESS);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn write_stdout(s: &str) -> bool {
    use std::io::Write;
    match std::io::stdout().write_all(s.as_bytes()) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => false,
        Err(e) => panic!("failed writing to stdout: {e}"),
    }
}

async fn cmd_build_view(args: BuildViewArgs) -> Result<ExitCode> {
    let (client, repo) = resolve_client_and_repo(&args.repo)?;
    let repo = require_repo(repo)?;
    let number = resolve_build_number(&client, &repo, args.number).await?;
    if args.json {
        let raw = client.build_raw(&repo, number).await?;
        println!("{}", serde_json::to_string_pretty(&raw)?);
        return Ok(ExitCode::SUCCESS);
    }
    let detail = client.build(&repo, number).await?;
    let b = &detail.build;
    let icon = status_icon(&b.status);
    let sha: String = b.commit_sha.chars().take(12).collect();
    println!(
        "build #{}  {icon} {}  {}  {sha}",
        b.number,
        b.status.label(),
        b.branch
    );
    let now = jiff::Timestamp::now();
    let timing = BuildTiming::of(b, &detail.attributes, &detail.effects);
    if let Some(breakdown) = timing.breakdown(now) {
        println!("time: {breakdown}");
    }
    if let Some(err) = &b.error {
        println!("error: {err}");
    }
    let total = detail.attributes.len();
    let failed: Vec<_> = detail
        .attributes
        .iter()
        .filter(|a| a.status.is_failure())
        .collect();
    let active: Vec<_> = detail
        .attributes
        .iter()
        .filter(|a| a.status.is_active())
        .collect();
    println!(
        "attributes: {total} total, {} failed, {} active",
        failed.len(),
        active.len()
    );
    for a in failed.iter().chain(active.iter()) {
        let dur = duration_between(a.started_at, a.finished_at, now)
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        println!(
            "  {} {} {}{dur}",
            status_icon(&a.status),
            a.status.label(),
            a.attr
        );
    }
    if !detail.effects.is_empty() {
        println!("effects:");
        for e in &detail.effects {
            let dur = duration_between(e.started_at, e.finished_at, now)
                .map(|d| format!(", {d}"))
                .unwrap_or_default();
            println!(
                "  {} {:<10} {} (run {}{dur})",
                status_icon(&e.status),
                e.status.label(),
                e.label(),
                e.id
            );
        }
    }
    Ok(if b.status.is_failure() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

async fn cmd_build_watch(args: BuildWatchArgs) -> Result<ExitCode> {
    let (client, repo) = resolve_client_and_repo(&args.repo)?;
    let repo = require_repo(repo)?;
    let number = resolve_build_number(&client, &repo, args.number).await?;

    let mut seen: BTreeMap<String, Status> = BTreeMap::new();
    let mut events = client.status_events().await.ok();

    loop {
        let detail = client.build(&repo, number).await?;
        let target_attrs: Vec<String> = if args.attrs.is_empty() {
            detail.attributes.iter().map(|a| a.attr.clone()).collect()
        } else if !detail.attributes.is_empty() {
            args.attrs
                .iter()
                .map(|q| resolve_attr(&detail.attributes, q).map(|a| a.attr.clone()))
                .collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };

        let now = jiff::Timestamp::now();
        for a in &detail.attributes {
            if !target_attrs.is_empty() && !target_attrs.contains(&a.attr) {
                continue;
            }
            if !a.status.is_active() && seen.get(&a.attr) != Some(&a.status) {
                let dur = duration_between(a.started_at, a.finished_at, now)
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                println!(
                    "{} {} {}{dur}",
                    status_icon(&a.status),
                    a.status.label(),
                    a.attr
                );
                seen.insert(a.attr.clone(), a.status.clone());
            }
        }

        if !args.attrs.is_empty() && !target_attrs.is_empty() {
            let watched: Vec<_> = detail
                .attributes
                .iter()
                .filter(|a| target_attrs.contains(&a.attr))
                .collect();
            if watched.iter().all(|a| !a.status.is_active()) {
                let any_failed = watched.iter().any(|a| a.status.is_failure());
                return Ok(if any_failed {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                });
            }
        }

        if !detail.build.status.is_active() {
            let failed = detail
                .attributes
                .iter()
                .filter(|a| a.status.is_failure())
                .count();
            println!(
                "{} {} build #{}: {} finished, {failed} failed",
                status_icon(&detail.build.status),
                detail.build.status.label(),
                detail.build.number,
                detail.attributes.len()
            );
            return Ok(if detail.build.status.is_failure() || failed > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            });
        }

        // Wait for an SSE cue for this build or fall back to a 2s poll.
        let build_id = detail.build.id;
        let wait = async {
            if let Some(stream) = events.as_mut() {
                while let Some(item) = stream.next().await {
                    if let Ok(ev) = item
                        && ev.build_id.is_none_or(|id| id == build_id)
                    {
                        return;
                    }
                }
                events = None;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        let _ = tokio::time::timeout(Duration::from_secs(3), wait).await;
    }
}

async fn cmd_build_control(verb: Verb, args: BuildControlArgs) -> Result<ExitCode> {
    let (client, repo) = resolve_client_and_repo(&args.repo)?;
    let repo = require_repo(repo)?;
    let number = resolve_build_number(&client, &repo, args.number).await?;

    let mut actions = Vec::new();
    if args.attrs.is_empty() && !args.effects && args.effect.is_empty() {
        actions.push(Action::new(verb, Target::Build));
    } else {
        let detail = client.build(&repo, number).await?;
        for q in &args.attrs {
            let a = resolve_attr(&detail.attributes, q)?;
            actions.push(Action::new(verb, Target::Attr(a.attr.clone())));
        }
        if args.effects {
            actions.push(Action::new(verb, Target::Effects));
        }
        for q in &args.effect {
            let e = resolve_effect(&detail.effects, q)?;
            actions.push(Action::new(
                verb,
                Target::Effect {
                    name: e.name.clone(),
                    kind: e.kind.clone(),
                },
            ));
        }
    }

    for action in &actions {
        println!("{action} (build #{number})");
        client.control(&repo, number, action).await?;
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_log(args: LogArgs) -> Result<ExitCode> {
    let (client, repo) = resolve_client_and_repo(&args.repo)?;
    let repo = require_repo(repo)?;

    if let Some(run_id) = args.effect_run {
        return print_effect_log(&client, &repo, run_id, args.tail, args.follow).await;
    }

    let number = resolve_build_number(&client, &repo, args.number).await?;
    let detail = client.build(&repo, number).await?;

    if let Some(effect_q) = &args.effect {
        let effect = resolve_effect(&detail.effects, effect_q)?;
        return print_effect_log(&client, &repo, effect.id, args.tail, args.follow).await;
    }

    if let Some(attr_q) = &args.attr {
        let attr = resolve_attr(&detail.attributes, attr_q)?;
        let text = client
            .log_text(&repo, number, &attr.attr, args.tail)
            .await?;
        print!("{text}");
        if args.follow && attr.status.is_active() {
            let mut stream = client.log_stream(&repo, number, &attr.attr).await?;
            while let Some(ev) = stream.next().await {
                match ev? {
                    LogEvent::Line { text } => println!("{text}"),
                    LogEvent::Done => break,
                    _ => {}
                }
            }
        }
        return Ok(if attr.status.is_failure() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }

    // No attr/effect specified: print failure summary with log tails.
    if let Some(err) = &detail.build.error {
        println!("build #{} error:\n{err}", detail.build.number);
    }
    let failed: Vec<_> = detail
        .attributes
        .iter()
        .filter(|a| a.status.is_failure())
        .collect();
    if failed.is_empty() && detail.build.error.is_none() {
        println!("build #{} has no failed attributes", detail.build.number);
        return Ok(ExitCode::SUCCESS);
    }
    for a in &failed {
        println!("\n── {} ({}) ──", a.attr, a.status.label());
        if let Ok(text) = client.log_text(&repo, number, &a.attr, args.tail).await {
            print!("{text}");
        }
    }
    Ok(ExitCode::FAILURE)
}

async fn cmd_schedule_run(args: ScheduleRunArgs) -> Result<ExitCode> {
    let (client, repo) = resolve_client_and_repo(&args.repo)?;
    let repo = require_repo(repo)?;
    let slug = format!("{}/{}", repo.owner, repo.name);
    let run = match client
        .run_schedule(&repo, &args.schedule, &args.effect)
        .await
    {
        Ok(run) => run,
        Err(err) if err.is_not_found() => anyhow::bail!(
            "{slug} has no schedule {:?} with effect {:?}; the names are \
             herculesCI.onSchedule.<schedule>.outputs.effects.<effect> in its flake",
            args.schedule,
            args.effect
        ),
        Err(err) => return Err(err.into()),
    };
    println!(
        "started {}/{} on {slug} (run {})",
        args.schedule, args.effect, run.run_id
    );
    if !args.follow {
        println!(
            "follow with: nbo log -R {slug} --effect-run {} --follow",
            run.run_id
        );
        return Ok(ExitCode::SUCCESS);
    }
    // A run just started is pending and has no log to stream yet.
    let mut state = client.effect_run(&repo, run.run_id).await?;
    while state.status == Status::Pending {
        tokio::time::sleep(Duration::from_secs(2)).await;
        state = client.effect_run(&repo, run.run_id).await?;
    }
    // A skipped run never gets a log.
    if matches!(state.status, Status::Skipped | Status::SkippedLocal) {
        let reason = state.skip_reason.as_deref().unwrap_or("no reason given");
        println!("skipped: {reason}");
        return Ok(ExitCode::SUCCESS);
    }
    print_effect_log(&client, &repo, run.run_id, 200, true).await
}

async fn print_effect_log(
    client: &Client,
    repo: &RepoRef,
    run_id: u64,
    tail: u32,
    follow: bool,
) -> Result<ExitCode> {
    if follow {
        let mut stream = client.effect_stream(repo, run_id, tail).await?;
        while let Some(ev) = stream.next().await {
            match ev? {
                EffectEvent::Text(text) => print!("{text}"),
                EffectEvent::Done => break,
            }
        }
    } else {
        let text = client.effect_run_text(repo, run_id, tail).await?;
        print!("{text}");
    }
    let run = client.effect_run(repo, run_id).await?;
    if let Some(err) = &run.error {
        eprintln!("error: {err}");
    }
    Ok(if run.status.is_failure() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
