mod mcp;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use vws_core::service::{
    self, Client, CreateParams, ForkParams, InspectParams, OptionalRepoParams, RecoverListing, RecoverParams, RemoveParams, RepoAddParams, RepoConfigParams, RepoParams,
    TemplateListParams, TemplateParams,
};
use vws_core::{
    BuildMode, CheckStatus, ConfigSource, CreateReport, DiskUsage, DoctorReport, Engine, Error, ForkReport, GcReport, InspectReport, MaintenanceReport, Phase, ProbeReport,
    RecoveredOperation, RemoveReport, RepoConfigView, RepoRecord, RepoRemoval, TemplateReport, TemplateStepStatus, TemplateView, WorkspaceView,
};

const IDLE_MAINTENANCE_AFTER: u64 = 600;
const REFRESH_TEMPLATES_EVERY: u64 = 30;
const FETCH_EVERY: u64 = 300;

#[derive(Parser)]
#[command(name = "vws", version, about = "Copy-on-write Git workspaces for parallel agents")]
struct Cli {
    #[arg(long, global = true, help = "State folder (default: $VWS_HOME or ~/.vws); must be on the same volume as your repositories")]
    home: Option<PathBuf>,
    #[arg(long, global = true, help = "Print machine-readable JSON")]
    json: bool,
    #[arg(long, global = true, help = "Run in this process even when a vws daemon is listening")]
    no_daemon: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(subcommand, about = "Register repositories, list them and manage their setup config")]
    Repo(RepoCommand),
    #[command(subcommand, about = "Build and list the clean templates workspaces are cloned from")]
    Template(TemplateCommand),
    #[command(about = "Create a workspace: a Git worktree whose files are copy-on-write clones of the template")]
    Create {
        #[arg(help = "Repository id, name or path")]
        repo: String,
        #[arg(help = "New branch for the workspace (omit with --detach)")]
        branch: Option<String>,
        #[arg(long, conflicts_with = "branch", help = "Check out --from without creating a branch (review checkouts, landing changes)")]
        detach: bool,
        #[arg(long, help = "Workspace name (default: the folder name); required with --detach unless --path is given")]
        name: Option<String>,
        #[arg(long, help = "Do not make the new branch track --from (Git's default tracks a remote-tracking start point)")]
        no_track: bool,
        #[arg(long, help = "Run the repository's post-checkout hook in the workspace after creating it")]
        run_hooks: bool,
        #[arg(
            long,
            value_name = "COMMITS",
            help = "Refresh the template first when its base has moved at least this many commits, or when a setup step would not be reused at the base tip"
        )]
        refresh_after: Option<u32>,
        #[arg(long, help = "Initialize submodules in the workspace (git submodule update --init --recursive); they are cloned, not shared")]
        submodules: bool,
        #[arg(
            long,
            value_name = "WORKTREE",
            num_args = 0..=1,
            help = "Clone the build caches listed under [caches] in the setup config from this worktree (default: the repository's main checkout)"
        )]
        seed_cache_from: Option<Option<PathBuf>>,
        #[arg(long, help = "Commit or ref to start from (default: the template's base)")]
        from: Option<String>,
        #[arg(long, help = "Workspace folder (default: <repo>.worktrees/<branch> next to the repository)")]
        path: Option<PathBuf>,
        #[arg(long, help = "Base branch whose template to use (default: the repository's base)")]
        base: Option<String>,
        #[arg(long, help = "Do not rerun setup steps whose inputs changed since the template; report them as stale")]
        no_setup: bool,
        #[arg(long, help = "Skip the final git diff-files check")]
        no_verify: bool,
        #[arg(long, help = "Fail instead of building a missing template")]
        no_template_build: bool,
    },
    #[command(about = "Copy a workspace, uncommitted changes and untracked files included, onto a new branch at the same commit")]
    Fork {
        #[arg(help = "Workspace id, name, branch or path")]
        workspace: String,
        #[arg(help = "New branch for the copy")]
        branch: String,
        #[arg(long, help = "Folder for the copy (default: <repo>.worktrees/<branch> next to the repository)")]
        path: Option<PathBuf>,
        #[arg(long, help = "Name for the copy (default: the folder name)")]
        name: Option<String>,
    },
    #[command(about = "List workspaces")]
    List {
        #[arg(help = "Only this repository")]
        repo: Option<String>,
    },
    #[command(about = "Show a workspace's Git state and real disk use")]
    Inspect {
        #[arg(help = "Workspace id, name, branch or path")]
        workspace: String,
        #[arg(long, help = "Skip measuring disk use")]
        no_usage: bool,
    },
    #[command(about = "Remove a workspace; refuses when it holds uncommitted or unpushed work")]
    Remove {
        #[arg(help = "Workspace id, name, branch or path")]
        workspace: String,
        #[arg(long, help = "Discard uncommitted changes and unpushed commits")]
        force: bool,
        #[arg(long, help = "Also delete the branch (only if merged, unless --force)")]
        delete_branch: bool,
    },
    #[command(about = "Delete old templates, forget missing workspaces, empty the trash and prune the operations log")]
    Gc,
    #[command(about = "Run git maintenance for repositories whose maintenance vws manages, or for one repository, when no vws operation is in flight")]
    Maintenance {
        #[arg(help = "Only this repository (default: every repository added with --manage-maintenance)")]
        repo: Option<String>,
    },
    #[command(about = "Finish or undo operations a crash interrupted (also runs automatically whenever vws starts)")]
    Recover {
        #[arg(long, help = "Also list the most recent operations from the log")]
        list: bool,
    },
    #[command(about = "Open a workspace in GitHub Desktop, VS Code or Finder")]
    Open {
        #[arg(help = "Workspace id, name, branch or path")]
        workspace: String,
        #[arg(long, value_enum, default_value = "finder", help = "Application to open it in")]
        app: App,
        #[arg(long, help = "Print the command instead of running it")]
        print: bool,
    },
    #[command(about = "Check Git, the filesystem, backups, registered repositories, templates, the trash and in-flight operations")]
    Doctor,
    #[command(about = "Serve the Model Context Protocol on stdin and stdout, with tools create, list, inspect, fork, remove and usage")]
    Mcp,
    #[command(about = "Serve requests over $VWS_HOME/vws.sock (newline-delimited JSON); other vws commands use it when it is running")]
    Daemon {
        #[arg(long, help = "Ask the running daemon to stop")]
        stop: bool,
        #[arg(long, conflicts_with = "stop", help = "Print a launchd agent definition that keeps the daemon running, then exit")]
        launchd_plist: bool,
        #[arg(
            long,
            conflicts_with_all = ["stop", "launchd_plist"],
            help = "Print a systemd user unit that keeps the daemon running (save it as ~/.config/systemd/user/vws.service, then run systemctl --user enable --now vws), then exit"
        )]
        systemd_unit: bool,
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = IDLE_MAINTENANCE_AFTER,
            help = "Run git maintenance on a repository registered with --manage-maintenance once it has been idle this long, at most once a day (0 turns it off)"
        )]
        idle_maintenance_after: u64,
        #[arg(
            long,
            conflicts_with = "stop",
            help = "Keep templates current in the background: fetch the base branch of every repository with a template, and refresh the template when a setup step's inputs, tools or definition changed there (off unless given)"
        )]
        background_refresh: bool,
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = REFRESH_TEMPLATES_EVERY,
            value_parser = clap::value_parser!(u64).range(1..),
            requires = "background_refresh",
            help = "With --background-refresh: how often to check each repository's base for setup changes"
        )]
        refresh_templates_every: u64,
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = FETCH_EVERY,
            requires = "background_refresh",
            help = "With --background-refresh: how often to fetch each repository's base branch; fetches by other tools count too (0 leaves fetching to them)"
        )]
        fetch_every: u64,
    },
    #[command(about = "Check a folder's filesystem and copy-on-write support")]
    Probe {
        #[arg(help = "Folder to check (default: current folder)")]
        path: Option<PathBuf>,
    },
    #[command(about = "Measure logical size and private (unshared) bytes of any folder")]
    Usage {
        #[arg(help = "Folder to measure")]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum RepoCommand {
    #[command(about = "Register a repository")]
    Add {
        #[arg(help = "Path to a checkout")]
        path: PathBuf,
        #[arg(long, help = "Default base branch (default: origin/HEAD or the current branch)")]
        base: Option<String>,
        #[arg(
            long,
            help = "Set gc.auto=0 in the repository so Git's automatic gc never runs during vws operations; run vws maintenance instead. The old value is restored by vws repo remove"
        )]
        manage_maintenance: bool,
    },
    #[command(about = "List registered repositories")]
    List,
    #[command(about = "Unregister a repository: delete its templates and restore gc.auto; refuses while it has workspaces")]
    Remove {
        #[arg(help = "Repository id, name or path")]
        repo: String,
    },
    #[command(about = "Show the setup config in effect (local override, committed .vws.toml or none), or set or clear the local override")]
    Config {
        #[arg(help = "Repository id, name or path")]
        repo: String,
        #[arg(long, conflicts_with = "clear", help = "Store this TOML file as the local setup config; it replaces the committed .vws.toml")]
        file: Option<PathBuf>,
        #[arg(long, help = "Remove the local setup config")]
        clear: bool,
    },
}

#[derive(Subcommand)]
enum TemplateCommand {
    #[command(about = "Build a fresh template for a base branch and make it current")]
    Build {
        #[arg(help = "Repository id, name or path")]
        repo: String,
        #[arg(long, help = "Base branch (default: the repository's base)")]
        base: Option<String>,
        #[arg(long, help = "Fetch the base branch from origin first")]
        fetch: bool,
        #[arg(long, help = "Do not run setup steps: the template holds tracked files only")]
        no_setup: bool,
    },
    #[command(about = "Bring the current template up to its base's tip by updating a clone of it, rerunning only the setup steps that changed")]
    Refresh {
        #[arg(help = "Repository id, name or path")]
        repo: String,
        #[arg(long, help = "Base branch (default: the repository's base)")]
        base: Option<String>,
        #[arg(long, help = "Fetch the base branch from origin first")]
        fetch: bool,
        #[arg(long, help = "Do not run setup steps")]
        no_setup: bool,
    },
    #[command(about = "List templates")]
    List {
        #[arg(help = "Only this repository")]
        repo: Option<String>,
        #[arg(long, help = "Also measure each template's logical size and private bytes")]
        usage: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum App {
    Desktop,
    Code,
    Finder,
}

fn open_command(app: App, path: String) -> Vec<String> {
    let program: &[&str] = match (app, cfg!(target_os = "macos")) {
        (App::Desktop, true) => &["open", "-a", "GitHub Desktop"],
        (App::Code, true) => &["open", "-a", "Visual Studio Code"],
        (App::Finder, true) => &["open"],
        (App::Desktop, false) => &["github-desktop"],
        (App::Code, false) => &["code"],
        (App::Finder, false) => &["xdg-open"],
    };
    program.iter().map(|part| part.to_string()).chain(std::iter::once(path)).collect()
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    match run(cli) {
        Ok(code) => code,
        Err(error) => {
            if json {
                println!("{}", serde_json::json!({ "error": error.to_string(), "code": error.exit_code() }));
            } else {
                eprintln!("error: {error}");
            }
            ExitCode::from(error.exit_code() as u8)
        }
    }
}

fn describe(operation: &RecoveredOperation) -> String {
    let step = operation.step.as_deref().unwrap_or("started");
    let error = operation.error.as_deref().map(|e| format!(": {e}")).unwrap_or_default();
    format!("{} {} (after {step}) {}{error}", operation.kind, operation.subject_id, operation.outcome)
}

enum Backend {
    Local(Engine),
    Daemon(Client),
}

fn environment() -> BTreeMap<String, String> {
    std::env::vars_os().filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))).collect()
}

fn connect(socket: &Path) -> Option<Client> {
    let mut client = Client::connect(socket).ok()?;
    let ping = client.call("ping", Value::Null, None, |_| {}).ok()?;
    (ping.get("protocol").and_then(Value::as_u64) == Some(u64::from(service::PROTOCOL_VERSION))).then_some(client)
}

impl Backend {
    fn open(home: Option<PathBuf>, no_daemon: bool) -> vws_core::Result<Self> {
        if !no_daemon && let Some(client) = connect(&service::socket_path(&vws_core::default_home(home.clone())?)) {
            return Ok(Self::Daemon(client));
        }
        let engine = Engine::open(home)?;
        Ok(Self::Local(engine))
    }

    fn call<T: DeserializeOwned>(&mut self, method: &str, params: impl Serialize) -> vws_core::Result<(Value, T)> {
        let params = serde_json::to_value(params).map_err(|error| Error::State(error.to_string()))?;
        let value = match self {
            Self::Local(engine) => service::dispatch(engine, method, params)?,
            Self::Daemon(client) => client.call(method, params, Some(environment()), |_| {})?,
        };
        let typed = serde_json::from_value(value.clone()).map_err(|error| Error::State(format!("unexpected result from {method}: {error}")))?;
        Ok((value, typed))
    }

    fn show<T: DeserializeOwned>(&mut self, json: bool, method: &str, params: impl Serialize, human: impl FnOnce(&T)) -> vws_core::Result<()> {
        let (value, typed) = self.call::<T>(method, params)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&value).unwrap_or_default());
        } else {
            human(&typed);
        }
        Ok(())
    }
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().map(|cwd| cwd.join(path)).unwrap_or_else(|_| path.to_path_buf()) }
}

fn selector(text: &str) -> String {
    let path = Path::new(text);
    if !path.is_absolute() && path.exists() { path.canonicalize().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| text.to_string()) } else { text.to_string() }
}

fn daemon_arguments(idle_maintenance_after: u64, background_refresh: bool, refresh_templates_every: u64, fetch_every: u64) -> Vec<String> {
    let mut arguments = Vec::new();
    if idle_maintenance_after != IDLE_MAINTENANCE_AFTER {
        arguments.extend(["--idle-maintenance-after".to_string(), idle_maintenance_after.to_string()]);
    }
    if background_refresh {
        arguments.push("--background-refresh".into());
        if refresh_templates_every != REFRESH_TEMPLATES_EVERY {
            arguments.extend(["--refresh-templates-every".to_string(), refresh_templates_every.to_string()]);
        }
        if fetch_every != FETCH_EVERY {
            arguments.extend(["--fetch-every".to_string(), fetch_every.to_string()]);
        }
    }
    arguments
}

fn launchd_plist(home: &Path, arguments: &[String]) -> vws_core::Result<String> {
    let program = std::env::current_exe().map_err(Error::io("finding the vws executable"))?;
    let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let path = escape(&std::env::var("PATH").unwrap_or_default());
    let log = escape(&home.join("daemon.log").to_string_lossy());
    let (program, home) = (escape(&program.to_string_lossy()), escape(&home.to_string_lossy()));
    let extra: String = arguments.iter().map(|argument| format!("\n    <string>{}</string>", escape(argument))).collect();
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>vws.daemon</string>
  <key>ProgramArguments</key>
  <array>
    <string>{program}</string>
    <string>--home</string>
    <string>{home}</string>
    <string>daemon</string>{extra}
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    ))
}

fn systemd_unit_file(home: &Path, arguments: &[String]) -> vws_core::Result<String> {
    let program = std::env::current_exe().map_err(Error::io("finding the vws executable"))?;
    let specifiers = |text: &str| text.replace('%', "%%");
    let quoted = |text: &str| format!("\"{}\"", specifiers(text).replace('\\', "\\\\").replace('"', "\\\"").replace('$', "$$"));
    let path = specifiers(&std::env::var("PATH").unwrap_or_default()).replace('\\', "\\\\").replace('"', "\\\"");
    let log = specifiers(&home.join("daemon.log").to_string_lossy());
    let extra: String = arguments.iter().map(|argument| format!(" {}", quoted(argument))).collect();
    Ok(format!(
        "[Unit]\nDescription=vws daemon\n\n[Service]\nExecStart={} --home {} daemon{extra}\nEnvironment=\"PATH={path}\"\nRestart=always\nStandardOutput=append:{log}\nStandardError=append:{log}\n\n[Install]\nWantedBy=default.target\n",
        quoted(&program.to_string_lossy()),
        quoted(&home.to_string_lossy())
    ))
}

fn describe_background_refresh(options: &service::DaemonOptions) -> String {
    match (options.refresh_templates_every, options.fetch_every) {
        (None, _) => "off; --background-refresh turns it on".into(),
        (Some(every), Some(fetch)) => format!("every {} s, fetching every {} s", every.as_secs(), fetch.as_secs()),
        (Some(every), None) => format!("every {} s, without fetching", every.as_secs()),
    }
}

fn daemon(home: Option<PathBuf>, stop: bool, plist: Option<&[String]>, options: service::DaemonOptions) -> vws_core::Result<()> {
    let folder = vws_core::default_home(home.clone())?;
    if let Some(arguments) = plist {
        print!("{}", launchd_plist(&absolute(&folder), arguments)?);
        return Ok(());
    }
    if stop {
        let mut client = Client::connect(&service::socket_path(&folder)).map_err(|_| Error::NotFound("no vws daemon is listening".into()))?;
        client.call("shutdown", Value::Null, None, |_| {})?;
        eprintln!("vws daemon stopped");
        return Ok(());
    }
    let engine = Engine::open(home)?;
    for operation in engine.recovered_at_open() {
        eprintln!("vws daemon: recovered an interrupted operation: {}", describe(&operation));
    }
    let socket = service::socket_path(engine.home());
    eprintln!("vws daemon {} listening on {}", env!("CARGO_PKG_VERSION"), socket.display());
    eprintln!("vws daemon: background template refresh {}", describe_background_refresh(&options));
    service::serve(engine, &socket, options)
}

fn doctor(backend: &mut Backend, json: bool) -> vws_core::Result<ExitCode> {
    let (value, report): (Value, DoctorReport) = backend.call("doctor", Value::Null)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&value).unwrap_or_default());
    } else {
        for check in &report.checks {
            let mark = match check.status {
                CheckStatus::Ok => "ok  ",
                CheckStatus::Warn => "warn",
                CheckStatus::Fail => "FAIL",
            };
            println!("{mark}  {:<28} {}", check.name, check.detail);
        }
    }
    Ok(if report.checks.iter().any(|check| check.status == CheckStatus::Fail) { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

fn run(cli: Cli) -> vws_core::Result<ExitCode> {
    let json = cli.json;
    if let Command::Daemon { stop, launchd_plist, systemd_unit, idle_maintenance_after, background_refresh, refresh_templates_every, fetch_every } = cli.command {
        let arguments = daemon_arguments(idle_maintenance_after, background_refresh, refresh_templates_every, fetch_every);
        if systemd_unit {
            print!("{}", systemd_unit_file(&absolute(&vws_core::default_home(cli.home)?), &arguments)?);
            return Ok(ExitCode::SUCCESS);
        }
        let seconds = |value: u64| (value > 0).then(|| std::time::Duration::from_secs(value));
        let options = service::DaemonOptions {
            idle_maintenance_after: seconds(idle_maintenance_after),
            refresh_templates_every: if background_refresh { seconds(refresh_templates_every) } else { None },
            fetch_every: seconds(fetch_every),
        };
        return daemon(cli.home, stop, launchd_plist.then_some(arguments.as_slice()), options).map(|_| ExitCode::SUCCESS);
    }
    match &cli.command {
        Command::Usage { path } => return usage(&absolute(path), json).map(|_| ExitCode::SUCCESS),
        Command::Probe { path } => return probe(&absolute(path.as_deref().unwrap_or(Path::new("."))), cli.home, json).map(|_| ExitCode::SUCCESS),
        _ => {}
    }
    let mut backend = Backend::open(cli.home, cli.no_daemon)?;
    if let Backend::Local(engine) = &backend
        && !matches!(cli.command, Command::Recover { .. })
    {
        for operation in engine.recovered_at_open() {
            eprintln!("vws: recovered an interrupted operation: {}", describe(&operation));
        }
    }
    if let Command::Doctor = cli.command {
        return doctor(&mut backend, json);
    }
    execute(cli.command, &mut backend, json).map(|_| ExitCode::SUCCESS)
}

fn print<T: Serialize>(json: bool, value: &T, human: impl FnOnce(&T)) -> vws_core::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(value).map_err(|error| Error::State(error.to_string()))?);
    } else {
        human(value);
    }
    Ok(())
}

fn usage(path: &Path, json: bool) -> vws_core::Result<()> {
    print(json, &vws_core::measure(path)?, |u: &DiskUsage| {
        println!("{}: {} files, {} symlinks, {} folders", path.display(), u.files, u.symlinks, u.directories);
        println!("  Logical:  {}", bytes(u.logical_bytes));
        println!("  Private:  {} (blocks no other file shares)", bytes(u.private_bytes));
    })
}

fn probe(path: &Path, home: Option<PathBuf>, json: bool) -> vws_core::Result<()> {
    let home = vws_core::default_home(home)?;
    print(json, &vws_core::probe(path, &home)?, |r: &ProbeReport| {
        println!("{}: {} ({} free of {})", r.path.display(), r.filesystem, bytes(r.free_bytes), bytes(r.total_bytes));
        println!("  Clone support:            {}", if r.clone_supported { "yes".to_string() } else { format!("no ({})", r.clone_error.clone().unwrap_or_default()) });
        println!("  Same volume as templates: {}", if r.same_volume_as_templates { "yes" } else { "no" });
    })
}

fn execute(command: Command, backend: &mut Backend, json: bool) -> vws_core::Result<()> {
    match command {
        Command::Daemon { .. } | Command::Doctor => Ok(()),
        Command::Mcp => mcp::serve(backend),
        Command::Repo(RepoCommand::Add { path, base, manage_maintenance }) => {
            backend.show(json, "repo.add", RepoAddParams { path: absolute(&path), base, manage_maintenance }, |r: &RepoRecord| {
                println!("Registered {} ({}) at {}, base {}", r.name, r.id, r.root.display(), r.base)
            })
        }
        Command::Repo(RepoCommand::List) => backend.show(json, "repo.list", Value::Null, |repos: &Vec<RepoRecord>| {
            for r in repos {
                println!("{:<14} {:<24} {:<12} {}", r.id, r.name, r.base, r.root.display());
            }
        }),
        Command::Repo(RepoCommand::Remove { repo }) => backend.show(json, "repo.remove", RepoParams { repo: selector(&repo) }, |r: &RepoRemoval| {
            println!("Unregistered {} ({}); deleted {} template(s)", r.repo.name, r.repo.id, r.templates_removed);
            if r.gc_auto_restored {
                println!("  Restored gc.auto to {}", r.repo.gc_auto_before.as_deref().unwrap_or("its default (unset)"));
            }
        }),
        Command::Maintenance { repo } => backend.show(json, "maintenance", OptionalRepoParams { repo: repo.as_deref().map(selector) }, |reports: &Vec<MaintenanceReport>| {
            if reports.is_empty() {
                println!("No repository has managed maintenance; add one with vws repo add --manage-maintenance");
            }
            for r in reports {
                println!("{:<24} {:<7} {}{}", r.repo, r.outcome, duration(r.ms), r.detail.as_deref().map(|d| format!("  {d}")).unwrap_or_default());
            }
        }),
        Command::Repo(RepoCommand::Config { repo, file, clear }) => {
            let set = file.map(|file| std::fs::read_to_string(&file).map_err(Error::io(format!("reading {}", file.display())))).transpose()?;
            backend.show(json, "repo.config", RepoConfigParams { repo: selector(&repo), set, clear }, show_config)
        }
        Command::Template(TemplateCommand::Refresh { repo, base, fetch, no_setup }) => {
            backend.show(json, "template.refresh", TemplateParams { repo: selector(&repo), base, fetch, setup: !no_setup }, show_template)
        }
        Command::Template(TemplateCommand::Build { repo, base, fetch, no_setup }) => {
            backend.show(json, "template.build", TemplateParams { repo: selector(&repo), base, fetch, setup: !no_setup }, show_template)
        }
        Command::Template(TemplateCommand::List { repo, usage }) => {
            backend.show(json, "template.list", TemplateListParams { repo: repo.as_deref().map(selector), usage }, |templates: &Vec<TemplateView>| {
                for view in templates {
                    let t = &view.template;
                    let size = view.usage.map(|u| format!("  {} logical, {} private", bytes(u.logical_bytes), bytes(u.private_bytes))).unwrap_or_default();
                    println!("{:<14} {:<8} {:<24} {} {}{size}", t.id, if t.current { "current" } else { "old" }, t.base_ref, short(&t.commit), t.tree.display());
                }
            })
        }
        Command::Open { workspace, app, print } => {
            let (_, report): (Value, InspectReport) = backend.call("inspect", InspectParams { workspace: selector(&workspace), usage: false })?;
            let command = open_command(app, report.workspace.path.to_string_lossy().into_owned());
            if print {
                if json {
                    println!("{}", serde_json::json!({ "command": command }));
                } else {
                    println!("{}", command.iter().map(|a| if a.contains(' ') { format!("'{a}'") } else { a.clone() }).collect::<Vec<_>>().join(" "));
                }
                return Ok(());
            }
            let status = std::process::Command::new(&command[0]).args(&command[1..]).status().map_err(Error::io(format!("running {}", command[0])))?;
            if status.success() { Ok(()) } else { Err(Error::Invalid(format!("{} failed; is the application installed?", command.join(" ")))) }
        }
        Command::Create {
            repo,
            branch,
            detach,
            name,
            no_track,
            run_hooks,
            refresh_after,
            submodules,
            seed_cache_from,
            from,
            path,
            base,
            no_setup,
            no_verify,
            no_template_build,
        } => {
            if branch.is_none() && !detach {
                return Err(Error::Invalid("give a branch name, or --detach for a workspace without a branch".into()));
            }
            let params = CreateParams {
                repo: selector(&repo),
                branch,
                name,
                from,
                path: path.as_deref().map(absolute),
                base,
                setup: !no_setup,
                verify: !no_verify,
                build_template: !no_template_build,
                track: !no_track,
                run_hooks,
                refresh_after,
                submodules,
                seed_caches: seed_cache_from.is_some(),
                seed_cache_from: seed_cache_from.flatten().as_deref().map(absolute),
            };
            backend.show(json, "create", params, show_workspace)
        }
        Command::Fork { workspace, branch, path, name } => {
            let params = ForkParams { workspace: selector(&workspace), branch, path: path.as_deref().map(absolute), name };
            backend.show(json, "fork", params, |r: &ForkReport| {
                let w = &r.workspace;
                println!("Workspace {} ({}) forked from {}", w.name, w.id, r.source);
                println!("  Path:         {}", w.path.display());
                println!("  Branch:       {} at {}", w.branch.as_deref().unwrap_or("(detached)"), short(&w.commit));
                println!("  Cloned:       {} top-level entries (copy-on-write)", r.cloned_entries);
                println!("  Index:        {} entries adopted, {} re-read (changed since the source's last refresh)", r.adopted, r.smudged);
                println!(
                    "  Path fixups:  {} applied{}",
                    r.fixups_applied,
                    if r.binary_fixups > 0 { format!("; {} binary files still name the source's path", r.binary_fixups) } else { String::new() }
                );
                phases(&r.phases, r.total_ms);
            })
        }
        Command::List { repo } => backend.show(json, "list", OptionalRepoParams { repo: repo.as_deref().map(selector) }, |list: &Vec<WorkspaceView>| {
            for w in list {
                println!(
                    "{:<14} {:<20} {:<32} {}{}",
                    w.record.id,
                    w.repo,
                    w.record.branch.as_deref().unwrap_or("(detached)"),
                    w.record.path.display(),
                    if w.exists { "" } else { "  (missing)" }
                );
            }
        }),
        Command::Inspect { workspace, no_usage } => backend.show(json, "inspect", InspectParams { workspace: selector(&workspace), usage: !no_usage }, |r: &InspectReport| {
            println!("Workspace {} ({}) in {}", r.workspace.name, r.workspace.id, r.repo);
            println!("  Path:     {}{}", r.workspace.path.display(), if r.exists { "" } else { " (missing)" });
            println!("  Branch:   {}", r.branch.clone().unwrap_or_else(|| "detached".into()));
            println!("  HEAD:     {}", r.head.as_deref().map(short).unwrap_or("-"));
            println!("  Changed:  {}", r.changed_paths.map(|c| c.to_string()).unwrap_or_else(|| "-".into()));
            if let Some(u) = &r.usage {
                println!("  Files:    {} files, {} symlinks, {} folders", u.files, u.symlinks, u.directories);
                println!("  Logical:  {}", bytes(u.logical_bytes));
                println!("  Private:  {} (blocks only this workspace owns)", bytes(u.private_bytes));
                println!("  Measured in {}", duration(r.usage_ms.unwrap_or(0)));
            }
        }),
        Command::Remove { workspace, force, delete_branch } => {
            backend.show(json, "remove", RemoveParams { workspace: selector(&workspace), force, delete_branch }, |r: &RemoveReport| {
                println!("Removed {} ({})", r.workspace.name, r.workspace.path.display());
                match (&r.workspace.branch, r.branch_deleted) {
                    (Some(branch), true) => println!("  Deleted branch {branch}"),
                    (Some(branch), false) => println!("  Kept branch {branch}"),
                    (None, _) => {}
                }
            })
        }
        Command::Gc => backend.show(json, "gc", Value::Null, |r: &GcReport| {
            println!(
                "Removed {} old templates, forgot {} missing workspaces, emptied {} trash entries, pruned {} old operations",
                r.templates_removed.len(),
                r.workspaces_forgotten.len(),
                r.trash_entries_removed,
                r.operations_pruned
            )
        }),
        Command::Recover { list: true } => backend.show(json, "recover", RecoverParams { list: true }, |r: &RecoverListing| {
            println!("Recovered {} interrupted operation(s)", r.recovered.len());
            for operation in &r.recovered {
                println!("  {}", describe(operation));
            }
            println!("Recent operations:");
            for o in &r.operations {
                println!("  {:<6} {:<9} {:<14} {:<15} {}", o.id, o.kind, o.subject_id, o.step.as_deref().unwrap_or("-"), o.status);
            }
        }),
        Command::Recover { list: false } => backend.show(json, "recover", RecoverParams { list: false }, |recovered: &Vec<RecoveredOperation>| {
            println!("Recovered {} interrupted operation(s)", recovered.len());
            for operation in recovered {
                println!("  {}", describe(operation));
            }
        }),
        Command::Usage { .. } | Command::Probe { .. } => Ok(()),
    }
}

fn show_workspace(r: &CreateReport) {
    let w = &r.workspace;
    println!("Workspace {} ({})", w.name, w.id);
    println!("  Path:         {}", w.path.display());
    println!("  Branch:       {} from {} at {}", w.branch.as_deref().unwrap_or("(detached)"), w.from, short(&w.commit));
    println!("  Cloned:       {} top-level entries (copy-on-write)", r.cloned_entries);
    println!("  Index:        {} entries adopted, {} re-read, {} refreshed", r.adopted, r.smudged, r.refreshed);
    let steps: Vec<String> = r
        .setup
        .iter()
        .map(|s| match (s.reason, s.ms) {
            (None, _) => format!("{} {}", s.name, s.status),
            (Some(reason), 0) => format!("{} {} ({reason})", s.name, s.status),
            (Some(reason), ms) => format!("{} {} ({reason}, {})", s.name, s.status, duration(ms)),
        })
        .collect();
    println!("  Setup:        {}", list_or_dash(&steps));
    if r.binary_fixups > 0 {
        println!("  Path fixups:  {} applied; {} binary files still name the template path", r.fixups_applied, r.binary_fixups);
    }
    if !r.copied.is_empty() || !r.missing.is_empty() {
        println!("  Copied:       {}{}", list_or_dash(&r.copied), if r.missing.is_empty() { String::new() } else { format!(" (not in the checkout: {})", r.missing.join(", ")) });
    }
    if let Some(caches) = &r.caches {
        let paths: Vec<String> = caches.paths.iter().map(|seed| format!("{} {}", seed.path, seed.status)).collect();
        println!("  Caches:       {} (from {})", list_or_dash(&paths), caches.from.display());
    }
    if let Some(hook) = &r.post_checkout {
        match hook.exit_code {
            Some(0) => println!("  Hooks:        post-checkout ran ({})", duration(hook.ms)),
            code => println!(
                "  Hooks:        post-checkout failed ({}): {}",
                code.map(|c| c.to_string()).unwrap_or_else(|| "signal".into()),
                hook.output.as_deref().unwrap_or_default()
            ),
        }
    }
    if r.template_refreshed {
        println!("  Template:     refreshed for this request");
    }
    if r.template_built {
        println!("  Template:     built for this request");
    }
    phases(&r.phases, r.total_ms);
}

fn show_template(r: &TemplateReport) {
    let t = &r.template;
    let steps: Vec<String> = t
        .setup
        .iter()
        .map(|s| match s.status {
            TemplateStepStatus::Ran => format!("{} {}", s.name, duration(s.ms)),
            TemplateStepStatus::Reused => format!("{} reused", s.name),
            TemplateStepStatus::Skipped => format!("{} skipped", s.name),
        })
        .collect();
    println!("Template {} for {} at {}", t.id, t.base_ref, short(&t.commit));
    match (r.mode, &r.previous, &r.reason) {
        (BuildMode::Current, _, _) => println!("  Already at its base's tip with unchanged setup; nothing to do"),
        (BuildMode::Incremental, Some(previous), _) => println!("  Refreshed from {previous}"),
        (BuildMode::Full, Some(previous), Some(reason)) => println!("  Full build instead of refreshing {previous}: {reason}"),
        _ => {}
    }
    println!("  Entries:      {}", t.entries);
    println!("  Config:       {}", source_name(t.config_source));
    println!("  Setup:        {}", list_or_dash(&steps));
    println!("  Outputs:      {}", list_or_dash(&t.outputs));
    let examples: Vec<String> = r.binary_fixup_examples.iter().map(|p| p.display().to_string()).collect();
    println!("  Path fixups:  {}", t.fixups.len());
    if t.binary_fixups > 0 {
        println!("  Binary files naming the template path (not rewritten): {} (for example {})", t.binary_fixups, examples.join(", "));
    }
    println!("  Rehashed:     {}", r.rehashed);
    phases(&r.phases, r.total_ms);
}

fn source_name(source: ConfigSource) -> &'static str {
    match source {
        ConfigSource::Local => "local override",
        ConfigSource::Committed => "committed .vws.toml",
        ConfigSource::None => "none (tracked files only)",
    }
}

fn list_or_dash(items: &[String]) -> String {
    if items.is_empty() { "-".into() } else { items.join(", ") }
}

fn show_config(view: &RepoConfigView) {
    let at = view.commit.as_deref().map(|c| format!(" at {}", short(c))).unwrap_or_default();
    println!("Setup config for {}: {}{at}", view.repo, source_name(view.source));
    if !view.text.trim().is_empty() {
        println!();
        println!("{}", view.text.trim_end());
    }
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(10)]
}

fn bytes(value: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = value as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < units.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{value} B") } else { format!("{size:.2} {}", units[unit]) }
}

fn duration(ms: u64) -> String {
    if ms >= 1000 { format!("{:.2}s", ms as f64 / 1000.0) } else { format!("{ms}ms") }
}

fn phases(phases: &[Phase], total: u64) {
    let parts: Vec<String> = phases.iter().map(|p| format!("{} {}", p.name, duration(p.ms))).collect();
    println!("  Time:         {} ({})", duration(total), parts.join(", "));
}
