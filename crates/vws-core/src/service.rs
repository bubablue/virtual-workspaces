use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::home::SOCKET_NAME;
use crate::support::{with_environment, with_progress};
use crate::{BuildMode, CreateRequest, Engine, Error, ForkRequest, Operation, Phase, RecoveredOperation, RemoveOptions, Result, TemplateOptions, setup};

pub const PROTOCOL_VERSION: u32 = 1;
const FINGERPRINT_CACHE_LIFETIME: Duration = Duration::from_secs(600);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const GIT_ACTIVITY_FILES: [&str; 6] = ["index", "HEAD", "logs/HEAD", "FETCH_HEAD", "ORIG_HEAD", "packed-refs"];
const TEMPLATE_RECHECK: Duration = Duration::from_secs(60 * 60);
const BACKGROUND_FETCH_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy)]
pub struct DaemonOptions {
    pub idle_maintenance_after: Option<Duration>,
    pub refresh_templates_every: Option<Duration>,
    pub fetch_every: Option<Duration>,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self { idle_maintenance_after: Some(Duration::from_secs(600)), refresh_templates_every: None, fetch_every: Some(Duration::from_secs(300)) }
    }
}
const MAX_SOCKET_PATH: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireError {
    pub message: String,
    pub code: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Reply {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoAddParams {
    pub path: PathBuf,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub manage_maintenance: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoParams {
    pub repo: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OptionalRepoParams {
    #[serde(default)]
    pub repo: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TemplateListParams {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub usage: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoConfigParams {
    pub repo: String,
    #[serde(default)]
    pub set: Option<String>,
    #[serde(default)]
    pub clear: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateParams {
    pub repo: String,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub fetch: bool,
    #[serde(default = "yes")]
    pub setup: bool,
}

impl TemplateParams {
    fn options(self) -> TemplateOptions {
        TemplateOptions { base: self.base, fetch: self.fetch, setup: self.setup }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateParams {
    pub repo: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default = "yes")]
    pub setup: bool,
    #[serde(default = "yes")]
    pub verify: bool,
    #[serde(default = "yes")]
    pub build_template: bool,
    #[serde(default = "yes")]
    pub track: bool,
    #[serde(default)]
    pub run_hooks: bool,
    #[serde(default)]
    pub refresh_after: Option<u32>,
    #[serde(default)]
    pub submodules: bool,
    #[serde(default)]
    pub seed_caches: bool,
    #[serde(default)]
    pub seed_cache_from: Option<PathBuf>,
}

impl CreateParams {
    fn into_request(self) -> CreateRequest {
        CreateRequest {
            repo: self.repo,
            branch: self.branch,
            name: self.name,
            from: self.from,
            path: self.path,
            base: self.base,
            setup: self.setup,
            verify: self.verify,
            build_template: self.build_template,
            track: self.track,
            run_hooks: self.run_hooks,
            refresh_after: self.refresh_after,
            submodules: self.submodules,
            seed_caches: self.seed_caches,
            seed_cache_from: self.seed_cache_from,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectParams {
    pub workspace: String,
    #[serde(default = "yes")]
    pub usage: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoveParams {
    pub workspace: String,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub delete_branch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkParams {
    pub workspace: String,
    pub branch: String,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecoverParams {
    #[serde(default)]
    pub list: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverListing {
    pub recovered: Vec<RecoveredOperation>,
    pub operations: Vec<Operation>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PathParams {
    pub path: PathBuf,
}

fn parameters<T: DeserializeOwned>(params: Value) -> Result<T> {
    let params = if params.is_null() { Value::Object(Default::default()) } else { params };
    serde_json::from_value(params).map_err(|error| Error::Invalid(format!("invalid parameters: {error}")))
}

fn json<T: Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|error| Error::State(format!("could not encode the result: {error}")))
}

pub fn dispatch(engine: &Engine, method: &str, params: Value) -> Result<Value> {
    match method {
        "ping" => Ok(serde_json::json!({ "version": env!("CARGO_PKG_VERSION"), "protocol": PROTOCOL_VERSION, "pid": std::process::id() })),
        "repo.add" => {
            let p: RepoAddParams = parameters(params)?;
            let mut repo = engine.add_repo(&p.path, p.base.as_deref())?;
            if p.manage_maintenance {
                repo = engine.manage_maintenance(&repo.id)?;
            }
            json(&repo)
        }
        "repo.list" => json(&engine.repos()?),
        "repo.config" => {
            let p: RepoConfigParams = parameters(params)?;
            let view = match (p.set, p.clear) {
                (Some(text), _) => engine.set_repo_config(&p.repo, &text)?,
                (None, true) => engine.clear_repo_config(&p.repo)?,
                (None, false) => engine.repo_config(&p.repo)?,
            };
            json(&view)
        }
        "repo.remove" => json(&engine.remove_repo(&parameters::<RepoParams>(params)?.repo)?),
        "template.build" => {
            let p: TemplateParams = parameters(params)?;
            let repo = p.repo.clone();
            json(&engine.build_template(&repo, p.options())?)
        }
        "template.refresh" => {
            let p: TemplateParams = parameters(params)?;
            let repo = p.repo.clone();
            json(&engine.refresh_template(&repo, p.options())?)
        }
        "template.list" => {
            let p: TemplateListParams = parameters(params)?;
            json(&engine.template_views(p.repo.as_deref(), p.usage)?)
        }
        "doctor" => json(&engine.doctor()?),
        "create" => json(&engine.create_workspace(parameters::<CreateParams>(params)?.into_request())?),
        "list" => json(&engine.workspaces(parameters::<OptionalRepoParams>(params)?.repo.as_deref())?),
        "inspect" => {
            let p: InspectParams = parameters(params)?;
            json(&engine.inspect_workspace(&p.workspace, p.usage)?)
        }
        "fork" => {
            let p: ForkParams = parameters(params)?;
            json(&engine.fork_workspace(&p.workspace, ForkRequest { branch: p.branch, path: p.path, name: p.name })?)
        }
        "remove" => {
            let p: RemoveParams = parameters(params)?;
            json(&engine.remove_workspace(&p.workspace, RemoveOptions { force: p.force, delete_branch: p.delete_branch })?)
        }
        "gc" => json(&engine.gc()?),
        "recover" => {
            let p: RecoverParams = parameters(params)?;
            let recovered = engine.recover()?;
            if p.list { json(&RecoverListing { recovered, operations: engine.operations(50)? }) } else { json(&recovered) }
        }
        "maintenance" => json(&engine.maintenance(parameters::<OptionalRepoParams>(params)?.repo.as_deref())?),
        "usage" => json(&engine.measure(&parameters::<PathParams>(params)?.path)?),
        "probe" => json(&engine.probe(&parameters::<PathParams>(params)?.path)?),
        other => Err(Error::Invalid(format!("unknown method {other}"))),
    }
}

pub fn socket_path(home: &Path) -> PathBuf {
    home.join(SOCKET_NAME)
}

struct Shared {
    engine: Engine,
    socket: PathBuf,
    queues: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    stopping: AtomicBool,
    started: Instant,
    activity: Mutex<HashMap<String, Instant>>,
    maintained: Mutex<HashMap<String, Instant>>,
}

impl Shared {
    fn queue(&self, repo_id: &str) -> Arc<Mutex<()>> {
        self.queues.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).entry(repo_id.to_string()).or_default().clone()
    }

    fn touch(&self, repo_id: &str) {
        self.activity.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(repo_id.to_string(), Instant::now());
    }

    fn due_for_maintenance(&self, repo: &vws_store::RepoRecord, idle: Duration) -> bool {
        let last_request = self.activity.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&repo.id).copied().unwrap_or(self.started);
        let last_run = self.maintained.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&repo.id).copied();
        last_request.elapsed() >= idle && last_run.is_none_or(|run| run.elapsed() >= MAINTENANCE_INTERVAL) && git_idle_for(&repo.common_dir, idle)
    }
}

fn git_idle_for(common_dir: &Path, idle: Duration) -> bool {
    let mut folders = vec![common_dir.to_path_buf()];
    if let Ok(worktrees) = fs::read_dir(common_dir.join("worktrees")) {
        folders.extend(worktrees.filter_map(|entry| entry.ok().map(|entry| entry.path())));
    }
    let now = SystemTime::now();
    folders
        .iter()
        .flat_map(|folder| GIT_ACTIVITY_FILES.iter().map(move |name| folder.join(name)))
        .filter_map(|file| fs::metadata(file).and_then(|metadata| metadata.modified()).ok())
        .all(|modified| now.duration_since(modified).is_ok_and(|age| age >= idle))
}

fn maintain_idle_repositories(shared: Arc<Shared>, idle: Duration) {
    let tick = (idle / 2).clamp(Duration::from_millis(200), Duration::from_secs(60));
    while !shared.stopping.load(Ordering::SeqCst) {
        thread::sleep(tick);
        let Ok(repos) = shared.engine.repos() else { continue };
        for repo in repos.into_iter().filter(|repo| repo.manages_maintenance) {
            if !shared.due_for_maintenance(&repo, idle) {
                continue;
            }
            let queue = shared.queue(&repo.id);
            let _turn = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if shared.stopping.load(Ordering::SeqCst) || !shared.due_for_maintenance(&repo, idle) {
                continue;
            }
            match shared.engine.maintenance(Some(&repo.id)) {
                Ok(reports) => {
                    for report in &reports {
                        let detail = report.detail.as_deref().map(|detail| format!(": {detail}")).unwrap_or_default();
                        eprintln!("vws daemon: idle maintenance {} {} ({} ms){detail}", report.repo, report.outcome, report.ms);
                    }
                    if reports.iter().all(|report| report.outcome != "busy") {
                        shared.maintained.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(repo.id.clone(), Instant::now());
                    }
                }
                Err(error) => eprintln!("vws daemon: idle maintenance {} failed: {error}", repo.name),
            }
        }
    }
}

struct TemplateWatch {
    shared: Arc<Shared>,
    fetch_every: Option<Duration>,
    checked: HashMap<String, (String, Instant)>,
    fetched: HashMap<String, Instant>,
    failing_fetches: HashSet<String>,
}

impl TemplateWatch {
    fn stopping(&self) -> bool {
        self.shared.stopping.load(Ordering::SeqCst)
    }

    fn fetch_if_due(&mut self, repo: &vws_store::RepoRecord) {
        let Some(every) = self.fetch_every else { return };
        if self.fetched.get(&repo.id).is_some_and(|last| last.elapsed() < every) {
            return;
        }
        self.fetched.insert(repo.id.clone(), Instant::now());
        match self.shared.engine.fetch_base(repo, BACKGROUND_FETCH_TIMEOUT) {
            Ok(_) => {
                if self.failing_fetches.remove(&repo.id) {
                    eprintln!("vws daemon: background fetch {} works again", repo.name);
                }
            }
            Err(error) => {
                if self.failing_fetches.insert(repo.id.clone()) {
                    eprintln!("vws daemon: background fetch {} failed: {error}", repo.name);
                }
            }
        }
    }

    fn due_for_check(&mut self, repo: &vws_store::RepoRecord) -> bool {
        let Ok(Some(key)) = self.shared.engine.template_watch_key(repo) else { return false };
        if self.checked.get(&repo.id).is_some_and(|(last, at)| *last == key && at.elapsed() < TEMPLATE_RECHECK) {
            return false;
        }
        self.checked.insert(repo.id.clone(), (key, Instant::now()));
        true
    }

    fn refresh_if_changed(&mut self, repo: &vws_store::RepoRecord) {
        let shared = self.shared.clone();
        let queue = shared.queue(&repo.id);
        let _turn = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.stopping() {
            return;
        }
        let change = match shared.engine.template_setup_change(repo) {
            Ok(Some(change)) => change,
            Ok(None) => return,
            Err(error) => {
                eprintln!("vws daemon: template check {} failed: {error}", repo.name);
                return;
            }
        };
        let _activity = Touch { shared: &shared, repo_id: repo.id.clone() }.started();
        let started = Instant::now();
        match shared.engine.refresh_template(&repo.id, TemplateOptions::default()) {
            Ok(report) => {
                let mode = match report.mode {
                    BuildMode::Full => "full",
                    BuildMode::Incremental => "incremental",
                    BuildMode::Current => "current",
                };
                eprintln!("vws daemon: template refresh {} {mode} ({} ms): {} {} changed", repo.name, started.elapsed().as_millis(), change.step, change.reason);
            }
            Err(error) => eprintln!("vws daemon: template refresh {} failed: {error}", repo.name),
        }
        if let Ok(Some(key)) = shared.engine.template_watch_key(repo) {
            self.checked.insert(repo.id.clone(), (key, Instant::now()));
        }
    }
}

fn refresh_templates(shared: Arc<Shared>, every: Duration, fetch_every: Option<Duration>) {
    let mut watch = TemplateWatch { shared, fetch_every, checked: HashMap::new(), fetched: HashMap::new(), failing_fetches: HashSet::new() };
    while !watch.stopping() {
        thread::sleep(every);
        let Ok(repos) = watch.shared.engine.repos() else { continue };
        for repo in repos {
            if watch.stopping() {
                return;
            }
            if !matches!(watch.shared.engine.current_template(&repo), Ok(Some(_))) {
                continue;
            }
            watch.fetch_if_due(&repo);
            if watch.due_for_check(&repo) {
                watch.refresh_if_changed(&repo);
            }
        }
    }
}

type Writer = Arc<Mutex<UnixStream>>;

fn send(writer: &Writer, reply: &Reply) {
    if let Ok(mut line) = serde_json::to_vec(reply) {
        line.push(b'\n');
        let mut stream = writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = stream.write_all(&line).and_then(|_| stream.flush());
    }
}

fn repo_scope(engine: &Engine, method: &str, params: &Value) -> Option<String> {
    let text = |key: &str| params.get(key).and_then(Value::as_str).map(str::to_string);
    match method {
        "create" | "template.build" | "template.refresh" | "repo.remove" | "maintenance" => engine.repo(&text("repo")?).ok().map(|repo| repo.id),
        "remove" | "fork" => engine.workspace(&text("workspace")?).ok().map(|(_, repo)| repo.id),
        _ => None,
    }
}

fn answer(shared: &Shared, writer: &Writer, request: Request) -> Reply {
    let scope = repo_scope(&shared.engine, &request.method, &request.params);
    let queue = scope.as_deref().map(|repo_id| shared.queue(repo_id));
    let _turn = queue.as_ref().map(|queue| queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    let _activity = scope.map(|repo_id| Touch { shared, repo_id }.started());
    let id = request.id;
    let events = writer.clone();
    let sink = move |phase: &Phase| send(&events, &Reply { id, event: Some("phase".into()), phase: Some(phase.clone()), ..Reply::default() });
    let engine = &shared.engine;
    let (method, params) = (request.method, request.params);
    let outcome = with_progress(sink, || match request.env {
        Some(environment) => with_environment(environment, || dispatch(engine, &method, params)),
        None => dispatch(engine, &method, params),
    });
    match outcome {
        Ok(result) => Reply { id, result: Some(result), ..Reply::default() },
        Err(error) => Reply { id, error: Some(WireError { message: error.to_string(), code: error.exit_code() }), ..Reply::default() },
    }
}

fn serve_connection(shared: Arc<Shared>, stream: UnixStream) {
    let Ok(clone) = stream.try_clone() else { return };
    let writer: Writer = Arc::new(Mutex::new(clone));
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return };
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                send(&writer, &Reply { error: Some(WireError { message: format!("invalid request: {error}"), code: 2 }), ..Reply::default() });
                continue;
            }
        };
        if request.method == "shutdown" {
            send(&writer, &Reply { id: request.id, result: Some(serde_json::json!({})), ..Reply::default() });
            shared.stopping.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&shared.socket);
            return;
        }
        let method = request.method.clone();
        let started = std::time::Instant::now();
        let reply = answer(&shared, &writer, request);
        let outcome = reply.error.as_ref().map(|error| format!("failed: {}", error.message)).unwrap_or_else(|| "ok".into());
        eprintln!("vws daemon: {method} {outcome} ({} ms)", started.elapsed().as_millis());
        send(&writer, &reply);
    }
}

struct Touch<'a> {
    shared: &'a Shared,
    repo_id: String,
}

impl Touch<'_> {
    fn started(self) -> Self {
        self.shared.touch(&self.repo_id);
        self
    }
}

impl Drop for Touch<'_> {
    fn drop(&mut self) {
        self.shared.touch(&self.repo_id);
    }
}

pub fn serve(engine: Engine, socket: &Path, options: DaemonOptions) -> Result<()> {
    if socket.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(Error::Invalid(format!("the socket path {} is longer than this system allows ({MAX_SOCKET_PATH} bytes); use a shorter --home", socket.display())));
    }
    if fs::symlink_metadata(socket).is_ok() {
        if UnixStream::connect(socket).is_ok() {
            return Err(Error::Conflict(format!("a vws daemon is already listening on {}", socket.display())));
        }
        fs::remove_file(socket).map_err(Error::io(format!("removing the stale socket {}", socket.display())))?;
    }
    let listener = UnixListener::bind(socket).map_err(Error::io(format!("listening on {}", socket.display())))?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600)).map_err(Error::io(format!("restricting {}", socket.display())))?;
    setup::enable_fingerprint_cache(FINGERPRINT_CACHE_LIFETIME);
    crate::trash::supervise(&engine.trash_folder());
    let shared = Arc::new(Shared {
        engine,
        socket: socket.to_path_buf(),
        queues: Mutex::new(HashMap::new()),
        stopping: AtomicBool::new(false),
        started: Instant::now(),
        activity: Mutex::new(HashMap::new()),
        maintained: Mutex::new(HashMap::new()),
    });
    if let Some(idle) = options.idle_maintenance_after {
        let shared = shared.clone();
        thread::spawn(move || maintain_idle_repositories(shared, idle));
    }
    if let Some(every) = options.refresh_templates_every {
        let shared = shared.clone();
        thread::spawn(move || refresh_templates(shared, every, options.fetch_every));
    }
    for connection in listener.incoming() {
        if shared.stopping.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(stream) = connection {
            let shared = shared.clone();
            thread::spawn(move || serve_connection(shared, stream));
        }
    }
    let _ = fs::remove_file(socket);
    Ok(())
}

pub struct Client {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
}

impl Client {
    pub fn connect(socket: &Path) -> std::io::Result<Self> {
        let writer = UnixStream::connect(socket)?;
        let reader = BufReader::new(writer.try_clone()?);
        Ok(Self { writer, reader, next_id: 1 })
    }

    pub fn call(&mut self, method: &str, params: Value, env: Option<BTreeMap<String, String>>, mut on_phase: impl FnMut(&Phase)) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request { id, method: method.to_string(), params, env }).map_err(|error| Error::State(error.to_string()))?;
        line.push(b'\n');
        self.writer.write_all(&line).map_err(Error::io("sending a request to the vws daemon"))?;
        loop {
            let mut text = String::new();
            let read = self.reader.read_line(&mut text).map_err(Error::io("reading from the vws daemon"))?;
            if read == 0 {
                return Err(Error::State("the vws daemon closed the connection before answering".into()));
            }
            let reply: Reply = serde_json::from_str(&text).map_err(|error| Error::State(format!("the vws daemon sent an invalid reply: {error}")))?;
            if reply.id != id {
                continue;
            }
            if let Some(phase) = &reply.phase {
                on_phase(phase);
            }
            if let Some(result) = reply.result {
                return Ok(result);
            }
            if let Some(error) = reply.error {
                return Err(Error::Remote { code: error.code, message: error.message });
            }
        }
    }
}
