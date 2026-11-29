use crate::config::{Config, DefaultCommand};
use crate::context;
use crate::doctor::DoctorEngine;
use crate::jj::JjClient;
use crate::lifecycle::{
    self, AdoptionRequest, BookmarkIntent, CreatedWorkspace, CreationPolicy, RepairRequest,
};
use crate::links;
use crate::merge::{self, MergeRequest};
use crate::observe::{ObservationEngine, RefreshMode, resolve_workspace_token};
use crate::shell::{self, Shell};
use crate::snapshot::{SnapshotEnvelope, WorkingCopyStatus};
use crate::workspace;
use anyhow::{Context, Result, bail};
use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{ArgValueCompleter, CompletionCandidate};
use serde::Serialize;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as FmtWrite;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Parser)]
#[command(
    name = "jw",
    version,
    about = "Jujutsu workspace switching",
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    /// Shell adapters reserve stdout for a selected workspace path.
    #[arg(long, hide = true, global = true)]
    ui_path: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    #[command(about = "Open the interactive workspace manager")]
    Ui,
    #[command(about = "Describe Git and JJ checkout context")]
    Context(ContextCommand),
    #[command(about = "Create one or more workspaces")]
    Add(AddCommand),
    #[command(
        visible_aliases = shell::SWITCH_ALIASES,
        about = "Switch to or create a workspace"
    )]
    Switch(SwitchCommand),
    #[command(aliases = ["l", "ls"], about = "List known workspaces")]
    List(ListCommand),
    #[command(about = "Explain one workspace's semantic state")]
    Status(StatusCommand),
    #[command(about = "Diagnose repository and workspace configuration")]
    Doctor(DoctorCommand),
    #[command(about = "Record an existing workspace as managed")]
    Adopt(AdoptCommand),
    #[command(about = "Repair existing managed workspace metadata")]
    Repair(RepairCommand),
    #[command(about = "Print a workspace path")]
    Path(PathCommand),
    #[command(
        alias = "rm",
        about = "Forget workspaces and delete their checkout directories by default"
    )]
    Remove(RemoveCommand),
    #[command(about = "Land a workspace before your @ or onto a bookmark, then remove it")]
    Merge(MergeCommand),
    #[command(about = "Forget missing workspaces")]
    Prune,
    #[command(
        about = "Reconcile an external workspace after its owner removed checkout and Git registration"
    )]
    ReconcileExternal { name: String },
    /// Internal: delete a directory that `jw remove` renamed aside. Runs detached.
    #[command(name = workspace::PURGE_RETIRED_COMMAND, hide = true)]
    PurgeRetiredDirectory { path: PathBuf },
    #[command(about = "Print the current workspace root")]
    Root,
    #[command(about = "Print the current workspace name")]
    Current,
    #[command(about = "Shell integration helpers")]
    Shell(ShellCommand),
    #[command(about = "Manage workspace links")]
    Links(LinksCommand),
    #[command(about = "Generate shell completions")]
    Completions(CompletionCommand),
}

#[derive(Debug, Args)]
struct AddCommand {
    #[arg(
        value_name = "NAME",
        num_args = 1..,
        required = true,
        add = ArgValueCompleter::new(complete_workspaces)
    )]
    names: Vec<String>,
    #[arg(
        long,
        value_name = "REVSET",
        help = "Create a new workspace at a revset"
    )]
    at: Option<String>,
    #[arg(
        short,
        long,
        value_name = "BOOKMARK",
        help = "Create a bookmark in a new workspace"
    )]
    bookmark: Option<String>,
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Do not create a bookmark for a new workspace"
    )]
    no_bookmark: bool,
    #[arg(long, action = ArgAction::SetTrue, help = "Skip applying workspace links")]
    no_links: bool,
    #[arg(
        long,
        action = ArgAction::SetTrue,
        conflicts_with = "no_cow",
        help = "Clone new workspace files from the current workspace with copy-on-write"
    )]
    cow: bool,
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Let JJ write every file of a new workspace, ignoring config"
    )]
    no_cow: bool,
    #[arg(
        long,
        conflicts_with = "no_colocate",
        help = "Create new workspaces with a Git worktree (JJ 0.46+)"
    )]
    colocate: bool,
    #[arg(long, help = "Override workspace.colocate for new workspaces")]
    no_colocate: bool,
}

#[derive(Debug, Args)]
struct SwitchCommand {
    #[arg(
        value_name = "NAME",
        num_args = 1..,
        required = true,
        add = ArgValueCompleter::new(complete_workspaces)
    )]
    names: Vec<String>,
    #[arg(
        long,
        value_name = "REVSET",
        help = "Create a new workspace at a revset"
    )]
    at: Option<String>,
    #[arg(
        short,
        long,
        value_name = "BOOKMARK",
        help = "Create a bookmark in a new workspace"
    )]
    bookmark: Option<String>,
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Do not create a bookmark for a new workspace"
    )]
    no_bookmark: bool,
    #[arg(
        short = 'x',
        long,
        value_name = "COMMAND",
        help = "Run a command after switching"
    )]
    execute: Option<String>,
    #[arg(long, hide = true, action = ArgAction::SetTrue)]
    print_path: bool,
    #[arg(long, action = ArgAction::SetTrue, help = "Skip applying workspace links")]
    no_links: bool,
    #[arg(
        long,
        action = ArgAction::SetTrue,
        conflicts_with = "no_cow",
        help = "Clone new workspace files from the current workspace with copy-on-write"
    )]
    cow: bool,
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Let JJ write every file of a new workspace, ignoring config"
    )]
    no_cow: bool,
    #[arg(
        long,
        conflicts_with = "no_colocate",
        help = "Create new workspaces with a Git worktree (JJ 0.46+)"
    )]
    colocate: bool,
    #[arg(long, help = "Override workspace.colocate for new workspaces")]
    no_colocate: bool,
    #[arg(last = true)]
    execute_args: Vec<String>,
}

#[derive(Debug, Args)]
struct LinksCommand {
    #[command(subcommand)]
    command: LinksSubcommand,
}

#[derive(Debug, Subcommand)]
enum LinksSubcommand {
    #[command(about = "Apply configured links to the current workspace")]
    Apply,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    #[default]
    Plain,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ListRefresh {
    None,
    Current,
    All,
}

impl From<ListRefresh> for RefreshMode {
    fn from(value: ListRefresh) -> Self {
        match value {
            ListRefresh::None => Self::None,
            ListRefresh::Current => Self::Current,
            ListRefresh::All => Self::All,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum StatusRefresh {
    None,
    Current,
}

impl From<StatusRefresh> for RefreshMode {
    fn from(value: StatusRefresh) -> Self {
        match value {
            StatusRefresh::None => Self::None,
            StatusRefresh::Current => Self::Current,
        }
    }
}

#[derive(Debug, Args)]
struct ListCommand {
    #[arg(long, value_enum, default_value_t)]
    format: OutputFormat,
    #[arg(long, value_enum)]
    refresh: Option<ListRefresh>,
}

#[derive(Debug, Args)]
struct StatusCommand {
    #[arg(
        value_name = "WORKSPACE",
        default_value = "@",
        add = ArgValueCompleter::new(complete_workspaces)
    )]
    workspace: String,
    #[arg(long, value_enum, default_value_t)]
    format: OutputFormat,
    #[arg(long, value_enum, default_value = "current")]
    refresh: StatusRefresh,
}

#[derive(Debug, Args)]
struct DoctorCommand {
    #[arg(long, value_enum, default_value_t)]
    format: OutputFormat,
}

#[derive(Debug, Args)]
struct ContextCommand {
    #[arg(value_name = "PATH", default_value = ".")]
    path: std::path::PathBuf,
    #[arg(long, value_enum, default_value = "human")]
    format: ContextFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ContextFormat {
    Human,
    Json,
}

#[derive(Debug, Args)]
struct AdoptCommand {
    #[arg(
        value_name = "NAME",
        add = ArgValueCompleter::new(complete_workspaces)
    )]
    name: String,
    #[arg(long, value_name = "REVSET", required = true)]
    base: String,
    #[arg(
        long,
        value_name = "BOOKMARK",
        help = "Record a bookmark association without creating or moving the bookmark"
    )]
    bookmark: Option<String>,
    #[arg(
        long,
        conflicts_with = "bookmark",
        action = ArgAction::SetTrue,
        help = "Do not record a bookmark association, even if a legacy marker exists"
    )]
    no_bookmark: bool,
}

#[derive(Debug, Args)]
struct RepairCommand {
    #[arg(
        value_name = "NAME",
        add = ArgValueCompleter::new(complete_workspaces)
    )]
    name: String,
    #[arg(long, value_name = "REVSET", required = true)]
    base: String,
    #[arg(
        long,
        value_name = "BOOKMARK",
        required_unless_present = "no_bookmark",
        conflicts_with = "no_bookmark",
        help = "Replace the bookmark association without creating or moving the bookmark"
    )]
    bookmark: Option<String>,
    #[arg(
        long,
        required_unless_present = "bookmark",
        conflicts_with = "bookmark",
        action = ArgAction::SetTrue,
        help = "Remove the bookmark association"
    )]
    no_bookmark: bool,
}

#[derive(Debug, Args)]
struct PathCommand {
    #[arg(
        value_name = "NAME",
        add = ArgValueCompleter::new(complete_workspaces)
    )]
    name: String,
}

#[derive(Debug, Args)]
struct RemoveCommand {
    #[arg(
        value_name = "NAME",
        add = ArgValueCompleter::new(complete_workspaces)
    )]
    names: Vec<String>,
    #[arg(long, action = ArgAction::SetTrue, help = "Forget the workspace but keep its directory")]
    keep_dir: bool,
    #[arg(
        long,
        conflicts_with = "keep_bookmark",
        action = ArgAction::SetTrue,
        help = "Delete associated bookmarks without prompting"
    )]
    delete_bookmark: bool,
    #[arg(
        long,
        conflicts_with = "delete_bookmark",
        action = ArgAction::SetTrue,
        help = "Keep associated bookmarks without prompting"
    )]
    keep_bookmark: bool,
}

#[derive(Debug, Args)]
struct MergeCommand {
    #[arg(
        value_name = "WORKSPACE",
        help = "Workspace to land [default: the current workspace, into the default workspace]",
        add = ArgValueCompleter::new(complete_workspaces)
    )]
    workspace: Option<String>,
    #[arg(
        short,
        long,
        value_name = "BOOKMARK",
        help = "Rebase onto a local bookmark and advance it [default: insert before the current workspace's @]",
        add = ArgValueCompleter::new(complete_merge_targets)
    )]
    into: Option<String>,
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Squash the workspace's revisions into one before landing"
    )]
    squash: bool,
    #[arg(
        long,
        requires = "into",
        action = ArgAction::SetTrue,
        help = "Push the --into bookmark after landing"
    )]
    push: bool,
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Forget the workspace but keep its directory, including untracked files"
    )]
    keep_dir: bool,
    #[arg(
        short,
        long,
        conflicts_with = "keep_dir",
        action = ArgAction::SetTrue,
        help = "Delete the directory even when it holds untracked files that would be lost"
    )]
    force: bool,
    #[arg(long, hide = true, action = ArgAction::SetTrue)]
    print_path: bool,
}

#[derive(Debug, Args)]
struct CompletionCommand {
    #[arg(value_enum)]
    shell: Shell,
}

#[derive(Debug, Args)]
struct ShellCommand {
    #[command(subcommand)]
    command: ShellSubcommand,
}

#[derive(Debug, Subcommand)]
enum ShellSubcommand {
    Init(ShellInitCommand),
    Completions(CompletionCommand),
}

#[derive(Debug, Args)]
struct ShellInitCommand {
    #[arg(value_enum)]
    shell: Shell,
}

pub fn run() -> Result<()> {
    shell::complete_if_requested(Cli::command);
    let cli = Cli::parse_from(normalized_args());

    let Some(command) = cli.command else {
        return run_default(cli.ui_path).map_err(context::add_workspace_hint);
    };
    let result = match command {
        Commands::Ui => run_ui(cli.ui_path),
        Commands::Context(cmd) => run_context(cmd),
        Commands::Add(cmd) => run_add(cmd),
        Commands::Switch(cmd) => run_switch(cmd),
        Commands::List(cmd) => run_list(cmd),
        Commands::Status(cmd) => run_status(cmd),
        Commands::Doctor(cmd) => run_doctor(cmd),
        Commands::Adopt(cmd) => run_adopt(cmd),
        Commands::Repair(cmd) => run_repair(cmd),
        Commands::Path(cmd) => run_path(cmd),
        Commands::Remove(cmd) => run_remove(cmd),
        Commands::Merge(cmd) => run_merge(cmd),
        Commands::Prune => run_prune(),
        Commands::ReconcileExternal { name } => {
            crate::ownership::reconcile(&name)?;
            println!("Reconciled external workspace: {name}; commits and bookmarks retained");
            Ok(())
        }
        Commands::PurgeRetiredDirectory { path } => workspace::purge_retired_directory(&path),
        Commands::Root => {
            workspace::workspace_root_current().and_then(|root| print_line(root.display()))
        }
        Commands::Current => workspace::current_workspace_name().and_then(print_line),
        Commands::Shell(cmd) => run_shell(cmd),
        Commands::Links(cmd) => run_links(cmd),
        Commands::Completions(cmd) => run_completions(cmd.shell),
    };
    result.map_err(context::add_workspace_hint)
}

fn print_help(shell_path: bool) -> Result<()> {
    let help = Cli::command().render_help().to_string();
    if shell_path {
        writeln!(io::stderr(), "{help}")?;
    } else {
        print_line(help)?;
    }
    Ok(())
}

fn run_default(shell_path: bool) -> Result<()> {
    // Pipes and scripts never unexpectedly enter raw terminal mode, even if config says `ui`.
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return print_help(shell_path);
    }
    match Config::load()?.default_command {
        DefaultCommand::Ui => run_ui(shell_path),
        DefaultCommand::Help => print_help(shell_path),
        DefaultCommand::List => {
            if shell_path {
                write!(io::stderr(), "{}", render_list_plain()?)?;
                Ok(())
            } else {
                run_list_plain()
            }
        }
    }
}

fn run_ui(shell_path: bool) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        bail!("jw ui requires a terminal on stdin and stderr; use jw list for scripts")
    }
    let config = Config::load()?;
    validate_trunk_revset(&config.trunk.revset)?;
    let Some(name) = crate::manager::run(&config.trunk.revset)? else {
        return Ok(());
    };
    let policy = CreationPolicy::load(None, None, false, false, None, 1)?;
    let outcome = lifecycle::switch_existing_workspace(&name, &policy)?;
    print_switch_path(&outcome.result)?;
    if !shell_path {
        eprintln!(
            "The destination is printed above. Enable `jw shell init <shell>` to change your shell directory automatically."
        );
    }
    Ok(())
}

fn run_context(cmd: ContextCommand) -> Result<()> {
    let report = context::discover(Some(&cmd.path));
    match cmd.format {
        ContextFormat::Human => write_text(&render_context_human(&report)),
        ContextFormat::Json => write_json(&report),
    }
}

fn render_context_human(report: &context::ContextReport) -> String {
    let mut output = String::new();
    writeln!(output, "path: {}", report.path.display()).expect("write string");
    writeln!(output, "git:").expect("write string");
    let git = &report.git;
    writeln!(
        output,
        "  checkout root: {}",
        display_optional_path(git.checkout_root.as_deref())
    )
    .expect("write string");
    writeln!(
        output,
        "  git dir: {}",
        display_optional_path(git.git_dir.as_deref())
    )
    .expect("write string");
    writeln!(
        output,
        "  common dir: {}",
        display_optional_path(git.common_dir.as_deref())
    )
    .expect("write string");
    writeln!(
        output,
        "  linked worktree: {}",
        display_optional(git.linked_worktree.as_ref())
    )
    .expect("write string");
    writeln!(
        output,
        "  HEAD: {}",
        git.head_commit.as_deref().unwrap_or("(unknown)")
    )
    .expect("write string");
    writeln!(
        output,
        "  ref: {}",
        git.head_ref.as_deref().unwrap_or("(detached or unknown)")
    )
    .expect("write string");
    let jj = &report.jj;
    writeln!(output, "jj:").expect("write string");
    writeln!(
        output,
        "  workspace root: {}",
        display_optional_path(jj.workspace_root.as_deref())
    )
    .expect("write string");
    writeln!(
        output,
        "  workspace name: {}",
        jj.workspace_name.as_deref().unwrap_or("(unknown)")
    )
    .expect("write string");
    writeln!(
        output,
        "  repository: {}",
        display_optional_path(jj.repository_path.as_deref())
    )
    .expect("write string");
    writeln!(
        output,
        "  Git backend: {}",
        display_optional_path(jj.git_backend_dir.as_deref())
    )
    .expect("write string");
    writeln!(
        output,
        "  Git backend common dir: {}",
        display_optional_path(jj.git_backend_common_dir.as_deref())
    )
    .expect("write string");
    writeln!(
        output,
        "  primary checkout: {}",
        display_optional_path(jj.primary_checkout.as_deref())
    )
    .expect("write string");
    writeln!(
        output,
        "  primary workspace: {}",
        jj.primary_workspace.as_deref().unwrap_or("(unknown)")
    )
    .expect("write string");
    if report.diagnostics.is_empty() {
        output.push_str("diagnostics: none\n");
    } else {
        output.push_str("diagnostics:\n");
        for diagnostic in &report.diagnostics {
            writeln!(
                output,
                "  [{:?}] {}: {}",
                diagnostic.severity, diagnostic.code, diagnostic.message
            )
            .expect("write string");
        }
    }
    output
}

fn display_optional_path(value: Option<&Path>) -> String {
    value.map_or_else(|| "(none)".to_owned(), |path| path.display().to_string())
}

fn display_optional<T: std::fmt::Display>(value: Option<&T>) -> String {
    value.map_or_else(|| "(none)".to_owned(), ToString::to_string)
}

fn normalized_args() -> Vec<OsString> {
    let mut args = std::env::args_os().collect::<Vec<_>>();
    if args
        .get(1)
        .and_then(|arg| arg.to_str())
        .is_some_and(|arg| shell::SWITCH_SHORTHANDS.contains(&arg))
    {
        let target = args[1].clone();
        args[1] = OsString::from("switch");
        args.insert(2, target);
    }
    args
}

fn run_add(cmd: AddCommand) -> Result<()> {
    let policy = CreationPolicy::load(
        cmd.at,
        cmd.bookmark,
        cmd.no_bookmark,
        cmd.no_links,
        copy_on_write_override(cmd.cow, cmd.no_cow),
        cmd.names.len(),
    )?
    .with_colocation_override(if cmd.colocate {
        Some(true)
    } else if cmd.no_colocate {
        Some(false)
    } else {
        None
    });
    let outcome = lifecycle::add_workspaces(&cmd.names, &policy)?;
    print_warnings(&outcome.warnings);
    for created in &outcome.created {
        print_created_workspace(created, false);
    }

    Ok(())
}

fn run_switch(cmd: SwitchCommand) -> Result<()> {
    if cmd.execute.is_none() && !cmd.execute_args.is_empty() {
        bail!("arguments after -- require --execute")
    }
    let policy = CreationPolicy::load(
        cmd.at,
        cmd.bookmark,
        cmd.no_bookmark,
        cmd.no_links,
        copy_on_write_override(cmd.cow, cmd.no_cow),
        cmd.names.len(),
    )?
    .with_colocation_override(if cmd.colocate {
        Some(true)
    } else if cmd.no_colocate {
        Some(false)
    } else {
        None
    });
    let outcome = lifecycle::switch_workspaces(&cmd.names, &policy)?;
    print_warnings(&outcome.warnings);
    for created in &outcome.intermediate {
        if !cmd.print_path {
            print_created_workspace(created, false);
        }
    }
    print_links_report(outcome.links.as_ref(), cmd.print_path);
    let result = outcome.result;

    if cmd.print_path {
        return print_switch_path(&result);
    }

    if let Some(command) = cmd.execute {
        return run_execute(&result.path, &command, &cmd.execute_args);
    }

    if result.created {
        println!("Created workspace: {}", result.workspace);
    } else {
        println!("Switched workspace: {}", result.workspace);
    }
    println!("  path: {}", result.path.display());
    if let Some(bookmark) = result.bookmark {
        println!("  bookmark: {bookmark}");
    }
    Ok(())
}

fn print_switch_path(result: &workspace::SwitchResult) -> Result<()> {
    let path = result
        .relative_subdir
        .as_ref()
        .map(|relative| result.path.join(relative));
    let path = path
        .as_ref()
        .filter(|path| path.is_dir())
        .unwrap_or(&result.path);
    print_line(path.display())
}

fn copy_on_write_override(cow: bool, no_cow: bool) -> Option<bool> {
    match (cow, no_cow) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("jw: warning: {warning}");
    }
}

fn print_created_workspace(created: &CreatedWorkspace, quiet: bool) {
    print_links_report(created.links.as_ref(), quiet);
    if quiet {
        return;
    }
    println!("Created workspace: {}", created.result.workspace);
    println!("  path: {}", created.result.path.display());
    if let Some(bookmark) = &created.result.bookmark {
        println!("  bookmark: {bookmark}");
    }
}

fn print_links_report(report: Option<&links::LinkApplyReport>, quiet: bool) {
    if quiet {
        return;
    }
    if let Some(report) = report
        && report.has_entries()
    {
        println!(
            "Links: {} created, {} already satisfied, {} missing target",
            report.linked, report.satisfied, report.skipped_missing_target
        );
    }
}

fn run_list(cmd: ListCommand) -> Result<()> {
    if cmd.format == OutputFormat::Plain {
        if cmd.refresh.is_some() {
            bail!("--refresh requires --format=json for `jw list`");
        }
        return run_list_plain();
    }

    let config = Config::load()?;
    validate_trunk_revset(&config.trunk.revset)?;
    let envelope = ObservationEngine::new(JjClient::current()?, config.trunk.revset)?
        .capture_list(cmd.refresh.unwrap_or(ListRefresh::Current).into())?;
    write_json(&envelope)
}

// Compatibility contract: plain list remains the pre-snapshot implementation. In particular, it
// does not load config, metadata, or trunk and therefore keeps its exact historical output.
fn run_list_plain() -> Result<()> {
    write_text(&render_list_plain()?)
}

fn render_list_plain() -> Result<String> {
    let inventory = workspace::WorkspaceInventory::load()?;
    let mut output = String::new();
    for entry in inventory.entries() {
        let marker = inventory.marker(&entry.name);

        // JJ 0.46 reports recorded paths even when the checkout has disappeared.
        let path = match entry.root.as_deref() {
            Some(path) => match std::fs::metadata(path) {
                Ok(_) => path.display().to_string(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    "(missing)".to_owned()
                }
                Err(error) => return Err(error).context("cannot inspect listed workspace path"),
            },
            None => "(missing)".to_owned(),
        };
        writeln!(output, "{marker} {}\t{path}", entry.name).expect("write string");
    }

    Ok(output)
}

fn run_status(cmd: StatusCommand) -> Result<()> {
    let config = Config::load()?;
    validate_trunk_revset(&config.trunk.revset)?;
    let envelope = ObservationEngine::new(JjClient::current()?, config.trunk.revset)?
        .capture_status(&cmd.workspace, cmd.refresh.into())?;
    match cmd.format {
        OutputFormat::Json => write_json(&envelope),
        OutputFormat::Plain => write_text(&render_status_plain(&envelope)),
    }
}

fn run_doctor(cmd: DoctorCommand) -> Result<()> {
    let doctor = match Config::load() {
        Ok(config) => DoctorEngine::current(config.trunk.revset)?,
        Err(error) => DoctorEngine::current_with_configuration_error(format!("{error:#}"))?,
    };
    let report = doctor.run();
    match cmd.format {
        OutputFormat::Json => write_json(&report)?,
        OutputFormat::Plain => write_text(&report.render_plain())?,
    }
    if report.has_errors() {
        bail!("doctor found repository errors")
    }
    Ok(())
}

fn run_adopt(cmd: AdoptCommand) -> Result<()> {
    let current_client = JjClient::current()?;
    let resolved = resolve_workspace_token(&current_client, &cmd.name)?;
    let path = resolved
        .path
        .filter(|path| path.is_dir())
        .with_context(|| format!("workspace path is missing or unusable: {}", resolved.name))?;

    let result = lifecycle::adopt_workspace(&AdoptionRequest {
        workspace_name: resolved.name.clone(),
        workspace_root: path.clone(),
        base_revset: cmd.base,
        bookmark: cmd.bookmark,
        no_bookmark: cmd.no_bookmark,
    })?;

    let bookmark = result
        .metadata
        .associated_bookmark
        .as_deref()
        .unwrap_or("(none)");
    let output = format!(
        "Adopted workspace: {}\n  path: {}\n  creation base: {}\n  frozen operation: {}\n  current revision: {} ({})\n  bookmark: {}\n  stack analysis: deferred to milestone 1\n",
        result.metadata.workspace_name,
        path.display(),
        result.metadata.creation_base_commit_id,
        result.metadata.creation_operation_id,
        result.current_revision.commit_id,
        result.current_revision.change_id,
        bookmark,
    );
    write_text(&output)
}

fn run_repair(cmd: RepairCommand) -> Result<()> {
    let bookmark = match cmd.bookmark {
        Some(bookmark) => BookmarkIntent::Associate(bookmark),
        None if cmd.no_bookmark => BookmarkIntent::None,
        None => unreachable!("clap requires explicit repair bookmark intent"),
    };
    let result = lifecycle::repair_workspace(&RepairRequest {
        workspace_name: cmd.name,
        base_revset: cmd.base,
        bookmark,
    })?;
    let previous_bookmark = result
        .previous
        .associated_bookmark
        .as_deref()
        .unwrap_or("(none)");
    let replacement_bookmark = result
        .replacement
        .associated_bookmark
        .as_deref()
        .unwrap_or("(none)");
    let output = format!(
        "Repaired workspace: {}\n  validation operation: {}\n  previous creation base: {}\n  creation base: {}\n  previous bookmark: {}\n  bookmark: {}\n",
        result.replacement.workspace_name,
        result.validation_operation_id,
        result.previous.creation_base_commit_id,
        result.replacement.creation_base_commit_id,
        previous_bookmark,
        replacement_bookmark,
    );
    write_text(&output)
}

fn validate_trunk_revset(revset: &str) -> Result<()> {
    if revset.trim().is_empty() {
        bail!("configured trunk revset is blank; set `[trunk].revset` to an exact-one revset")
    }
    Ok(())
}

fn render_status_plain(envelope: &SnapshotEnvelope) -> String {
    let workspace = envelope
        .workspaces
        .first()
        .expect("status envelope contains one workspace");
    let mut output = String::new();
    writeln!(output, "workspace: {}", workspace.name).expect("write string");
    writeln!(output, "operation: {}", envelope.repository.operation_id).expect("write string");
    writeln!(
        output,
        "path: {}",
        workspace
            .path
            .as_deref()
            .map_or_else(|| "(missing)".into(), |path| path.display().to_string())
    )
    .expect("write string");
    writeln!(
        output,
        "roles: current={} previous={} default={}",
        workspace.role.current, workspace.role.previous, workspace.role.default
    )
    .expect("write string");
    writeln!(output, "management: {:?}", workspace.management).expect("write string");
    writeln!(
        output,
        "working copy: {}{}",
        describe_working_copy(workspace.working_copy),
        if workspace.working_copy_refreshed {
            " (refreshed)"
        } else {
            " (not refreshed)"
        }
    )
    .expect("write string");
    writeln!(
        output,
        "revision: {} ({}) {}",
        workspace.commit_id, workspace.change_id, workspace.description
    )
    .expect("write string");
    writeln!(
        output,
        "trunk: {} ({})",
        envelope.repository.trunk.commit_id, envelope.repository.trunk.revset
    )
    .expect("write string");
    if workspace.hazards.is_empty() {
        output.push_str("hazards: none\n");
    } else {
        output.push_str("hazards:\n");
        for hazard in &workspace.hazards {
            writeln!(output, "  {:?}: {}", hazard.id, hazard.message).expect("write string");
        }
    }
    output
}

fn describe_working_copy(status: WorkingCopyStatus) -> String {
    match status {
        WorkingCopyStatus::Empty => "empty".to_owned(),
        WorkingCopyStatus::Modified {
            files,
            added,
            removed,
        } => format!("modified ({files} files, +{added}/-{removed})"),
        WorkingCopyStatus::Conflicted { conflicts } => {
            format!("conflicted ({conflicts} files)")
        }
        WorkingCopyStatus::Stale => "stale".to_owned(),
        WorkingCopyStatus::Unknown => "unknown".to_owned(),
    }
}

fn write_json(value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value).context("failed to serialize JSON output")?;
    bytes.push(b'\n');
    write_bytes(&bytes)
}

fn write_text(value: &str) -> Result<()> {
    write_bytes(value.as_bytes())
}

fn write_bytes(bytes: &[u8]) -> Result<()> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle.write_all(bytes).context("failed to write stdout")?;
    Ok(())
}

fn run_path(cmd: PathCommand) -> Result<()> {
    print_line(workspace::path_for_workspace(&cmd.name)?.display())
}

fn run_remove(cmd: RemoveCommand) -> Result<()> {
    let delete_dir = !cmd.keep_dir;
    let inventory = workspace::WorkspaceInventory::load()?;
    let plans = if cmd.names.is_empty() {
        vec![workspace::plan_remove_workspace(
            &inventory, None, delete_dir,
        )?]
    } else {
        cmd.names
            .iter()
            .map(|name| {
                workspace::plan_remove_workspace(&inventory, Some(name), delete_dir)
                    .with_context(|| format!("failed to remove workspace {name}"))
            })
            .collect::<Result<Vec<_>>>()?
    };

    let mut planned = HashSet::new();
    for plan in &plans {
        if !planned.insert(plan.workspace.as_str()) {
            bail!("workspace listed more than once: {}", plan.workspace)
        }
    }

    let mut choices = Vec::with_capacity(plans.len());
    for plan in plans {
        let delete_bookmarks = choose_bookmark_removal(&plan, &cmd)?;
        choices.push((plan, delete_bookmarks));
    }
    for (plan, delete_bookmarks) in choices {
        let result = workspace::execute_remove_workspace(plan, delete_bookmarks)?;
        print_remove_result(&result);
    }
    Ok(())
}

fn choose_bookmark_removal(plan: &workspace::RemovalPlan, cmd: &RemoveCommand) -> Result<bool> {
    Ok(if plan.bookmarks.is_empty() || cmd.keep_bookmark {
        false
    } else if cmd.delete_bookmark {
        true
    } else {
        prompt_delete_bookmarks(&plan.bookmarks)?
    })
}

fn prompt_delete_bookmarks(bookmarks: &[String]) -> Result<bool> {
    let label = if bookmarks.len() == 1 {
        format!("bookmark '{}'", bookmarks[0])
    } else {
        format!("bookmarks {}", bookmarks.join(", "))
    };
    let mut stderr = io::stderr().lock();
    write!(stderr, "Delete associated {label}? [y/N] ")
        .context("failed to write bookmark prompt")?;
    stderr.flush().context("failed to flush bookmark prompt")?;

    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("failed to read bookmark prompt")?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn print_remove_result(result: &workspace::RemovalResult) {
    print!("{}", render_remove_result(result));
}

fn render_remove_result(result: &workspace::RemovalResult) -> String {
    let mut output = String::new();
    writeln!(output, "Forgot workspace: {}", result.workspace).expect("write string");
    if result.deleted_dir {
        writeln!(output, "Deleted directory: {}", result.path.display()).expect("write string");
    }
    for bookmark in &result.deleted_bookmarks {
        writeln!(output, "Deleted bookmark: {bookmark}").expect("write string");
    }
    output
}

fn run_merge(cmd: MergeCommand) -> Result<()> {
    let outcome = merge::merge_workspace(&MergeRequest {
        workspace: cmd.workspace,
        into: cmd.into,
        squash: cmd.squash,
        push: cmd.push,
        keep_dir: cmd.keep_dir,
        force: cmd.force,
    })?;
    print_warnings(&outcome.warnings);
    let mut report = String::new();
    match outcome.landed {
        0 => writeln!(
            report,
            "Workspace {} was already in {}",
            outcome.workspace, outcome.target
        ),
        landed => writeln!(
            report,
            "Landed workspace {} into {}: {landed} revision(s){}",
            outcome.workspace,
            outcome.target,
            if outcome.squashed { ", squashed" } else { "" }
        ),
    }
    .expect("write string");
    if outcome.pushed {
        writeln!(report, "Pushed {}", outcome.target).expect("write string");
    }
    report.push_str(&render_remove_result(&outcome.removal));

    // Shell adapters capture stdout as the destination of the removed workspace's shell.
    if cmd.print_path {
        eprint!("{report}");
        return print_line(outcome.destination.display());
    }
    print!("{report}");
    println!("  path: {}", outcome.destination.display());
    Ok(())
}

fn run_prune() -> Result<()> {
    let removed = workspace::prune_missing_workspaces()?;
    for name in &removed {
        println!("Forgetting missing workspace: {name}");
    }
    println!("Pruned {} workspace(s)", removed.len());
    Ok(())
}

fn run_shell(cmd: ShellCommand) -> Result<()> {
    match cmd.command {
        ShellSubcommand::Init(cmd) => print_line(shell::init_script(cmd.shell)?),
        ShellSubcommand::Completions(cmd) => run_completions(cmd.shell),
    }
}

fn run_completions(shell: Shell) -> Result<()> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    shell::write_completions(shell, &mut handle)?;
    Ok(())
}

fn run_links(cmd: LinksCommand) -> Result<()> {
    match cmd.command {
        LinksSubcommand::Apply => {
            let inventory = workspace::WorkspaceInventory::load()?;
            let config_root = inventory
                .root(inventory.default_name()?)
                .context("failed to locate default workspace link configuration")?;
            let report = links::apply_workspace_links(&config_root, inventory.current_root())?;
            println!(
                "Links: {} created, {} already satisfied, {} missing target",
                report.linked, report.satisfied, report.skipped_missing_target
            );
            Ok(())
        }
    }
}

fn run_execute(cwd: &Path, command: &str, args: &[String]) -> Result<()> {
    let status = if cfg!(windows) {
        let mut full = String::from(command);
        for arg in args {
            full.push(' ');
            full.push_str(&shlex::try_quote(arg).unwrap_or_else(|_| arg.into()));
        }
        Command::new("cmd")
            .arg("/C")
            .arg(full)
            .current_dir(cwd)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("failed to execute command")?
    } else {
        let mut full = String::from(command);
        for arg in args {
            full.push(' ');
            full.push_str(&shlex::try_quote(arg).unwrap_or_else(|_| arg.into()));
        }
        Command::new("sh")
            .arg("-lc")
            .arg(full)
            .current_dir(cwd)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("failed to execute command")?
    };

    if status.success() {
        Ok(())
    } else {
        bail!("execute command exited with {status}")
    }
}

fn print_line(value: impl std::fmt::Display) -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{value}").context("failed to write stdout")?;
    Ok(())
}

fn complete_workspaces(current: &OsStr) -> Vec<CompletionCandidate> {
    complete_from(
        current,
        "workspaces",
        workspace::completion_workspace_candidates(),
    )
}

fn complete_merge_targets(current: &OsStr) -> Vec<CompletionCandidate> {
    complete_from(current, "bookmarks", merge::completion_target_candidates())
}

fn complete_from(
    current: &OsStr,
    kind: &str,
    candidates: Result<Vec<(String, String)>>,
) -> Vec<CompletionCandidate> {
    let current = current.to_string_lossy();
    let candidates = match candidates {
        Ok(candidates) => candidates,
        Err(error) => {
            eprintln!("jw: failed to complete {kind}: {error:#}");
            return Vec::new();
        }
    };

    candidates
        .into_iter()
        .filter(|(candidate, _)| candidate.starts_with(current.as_ref()))
        .map(|(candidate, description)| {
            CompletionCandidate::new(candidate).help(Some(description.into()))
        })
        .collect()
}
