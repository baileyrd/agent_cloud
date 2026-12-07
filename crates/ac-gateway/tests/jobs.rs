//! The task API (ADR-010) over the real registry: the job supervisor and routes with a fake
//! runner behind the `JobRunner` seam, the HTTP surface over a loopback socket, and the `ctr`
//! runner itself against platform-mock's spawner.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ac_ctr::{CtrConfig, CtrRuntime};
use ac_domain::changes::Changed;
use ac_domain::health::Pressure;
use ac_domain::job::{Credential, ModelUrl};
use ac_domain::schedule::Limits;
use ac_domain::{AgentId, JobId, State};
use ac_fleet::Fleet;
use ac_gateway::admin::Admin;
use ac_gateway::jobs::{self, Answer, Changes, EgressLog, JobRunner, Jobs, Part, Probe, Route};
use ac_gateway::tokens::{self, Agents, Keys, Scopes, Token, TokenFile, Tokens};
use ac_gateway::viewer::Hub;
use ac_gateway::web::App;
use ac_gateway::{Api, Busy};
use ac_ports::{HostLoad, Images, JobStore, PortError, Runtime, SessionStore};
use ac_store::EngineStore;
use platform::process::ExitStatus;
use platform_mock::MockSpawner;
use rusty_serve::Server;

const TOKEN: &str = "s3cret";

fn tmp() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("ac-jobs-{}-{n}", std::process::id()))
}

fn agent(s: &str) -> AgentId {
    AgentId::parse(s).unwrap_or_else(|e| panic!("{e}"))
}

// ---- a fake runner ---------------------------------------------------------------------------

#[derive(Default)]
struct World {
    /// (job, prompt, timeout, flags) per start.
    starts: Vec<(String, Vec<u8>, u32, Vec<String>)>,
    /// The credential each start was handed (job, secret).
    credentials: Vec<(String, Option<String>)>,
    /// The model URL each start was handed (job, url).
    models: Vec<(String, Option<String>)>,
    /// What every `read` appends, as an agent echoing its credential would.
    echo: String,
    /// What `status` reports per job; `Running` if absent.
    status: HashMap<String, Probe>,
    statuses: usize,
    kills: Vec<String>,
    kill_fails: bool,
    start_fails: bool,
    /// Jobs with a start snapshot, and what each changed.
    snapshots: HashMap<String, Vec<String>>,
    /// Jobs whose end snapshot was taken, in order.
    sealed: Vec<String>,
    /// Jobs whose compare began, in order (before the gate).
    listing: Vec<String>,
    /// Jobs whose changes were compared, in order.
    ended: Vec<String>,
    /// Jobs whose snapshots were dropped uncompared.
    discarded: Vec<String>,
    /// Every compare finds more than the listing cap holds.
    too_many: bool,
    /// Every compare fails (a `btrfs send` that timed out).
    diff_fails: bool,
    /// Every start snapshot fails (a full disk).
    begin_fails: bool,
    /// How many `leftovers` calls fail before one succeeds.
    leftovers_fail: usize,
    /// Jobs with snapshots on disk from an earlier run, as `leftovers` reports them.
    leftovers: Vec<(AgentId, JobId)>,
    /// Each job's stream-json log, when a test writes one (`read` of the stream then returns it).
    logs: HashMap<String, Vec<u8>>,
    /// Every `read_from` fails (the agent stopped).
    read_from_fails: bool,
}

#[derive(Clone, Default)]
/// The world, the gate on change listings, and the gate on end snapshots.
struct Fake(Arc<Mutex<World>>, Arc<Gate>, Arc<Gate>);

/// Holds the fake's change listing until released, standing in for a `btrfs send` and dump of a
/// job that made millions of files. Bounded, so a test that never releases it cannot hang.
#[derive(Default)]
struct Gate {
    held: Mutex<bool>,
    open: Condvar,
}

impl Gate {
    fn hold(&self) {
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }
    fn release(&self) {
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.open.notify_all();
    }
    fn pass(&self) {
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .open
            .wait_timeout_while(held, Duration::from_secs(10), |h| *h);
    }
}

impl Fake {
    fn w(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn gate(&self) -> &Gate {
        &self.1
    }
    fn seal_gate(&self) -> &Gate {
        &self.2
    }
    fn set(&self, job: &str, p: Probe) {
        self.w().status.insert(job.to_owned(), p);
    }
}

impl JobRunner for Fake {
    fn start(
        &self,
        _: &AgentId,
        job: &JobId,
        prompt: &[u8],
        credential: Option<&Credential>,
        model: Option<&ModelUrl>,
        timeout: u32,
        claude: &[String],
    ) -> Result<(), String> {
        let mut w = self.w();
        if w.start_fails {
            return Err("no VM".into());
        }
        w.credentials
            .push((job.to_string(), credential.map(|c| c.expose().to_owned())));
        w.models
            .push((job.to_string(), model.map(|m| m.as_str().to_owned())));
        w.starts
            .push((job.to_string(), prompt.to_vec(), timeout, claude.to_vec()));
        Ok(())
    }
    /// The marker appears once the test says how the job ended.
    fn finished(&self, _: &AgentId, job: &JobId) -> bool {
        self.w()
            .status
            .get(job.as_str())
            .is_some_and(|p| *p != Probe::Running)
    }
    fn status(&self, _: &AgentId, job: &JobId) -> Result<Probe, String> {
        let mut w = self.w();
        w.statuses += 1;
        Ok(w.status
            .get(job.as_str())
            .copied()
            .unwrap_or(Probe::Running))
    }
    fn kill(&self, _: &AgentId, job: &JobId) -> Result<(), String> {
        let mut w = self.w();
        if w.kill_fails {
            return Err("alive: 42".into());
        }
        w.kills.push(job.to_string());
        w.status.insert(job.to_string(), Probe::Gone);
        Ok(())
    }
    fn read(&self, _: &AgentId, job: &JobId, part: Part) -> Result<Vec<u8>, String> {
        // Like the real `tail -c STREAM_CAP`: a long log's host copy is its end.
        if let (Part::Stream, Some(log)) = (part, self.w().logs.get(job.as_str())) {
            return Ok(log[log.len().saturating_sub(jobs::STREAM_CAP)..].to_vec());
        }
        let echo = self.w().echo.clone();
        Ok(match part {
            Part::Result => format!("result of {job} <script>{echo}").into_bytes(),
            Part::Stream => format!("{{\"type\":\"result\"}}\n{echo}").into_bytes(),
        })
    }

    fn read_from(&self, _: &AgentId, job: &JobId, offset: u64) -> Result<Vec<u8>, String> {
        let w = self.w();
        if w.read_from_fails {
            return Err("agent stopped".to_owned());
        }
        let log = w.logs.get(job.as_str()).ok_or("no such file")?;
        let start = usize::try_from(offset)
            .map_err(|e| e.to_string())?
            .min(log.len());
        let end = (start + jobs::EVENTS_CHUNK).min(log.len());
        Ok(log[start..end].to_vec())
    }
}

impl Changes for Fake {
    fn begin(&self, _: &AgentId, job: &JobId) -> Result<(), String> {
        if self.w().begin_fails {
            return Err("btrfs subvolume snapshot: No space left on device".into());
        }
        let paths = [
            ".jobs/j/prompt.txt",
            ".job-j.done",
            "src/main.rs",
            "src/.jobs",
        ];
        let paths = paths.map(str::to_owned).to_vec();
        self.w().snapshots.insert(job.to_string(), paths);
        Ok(())
    }
    fn end(&self, _: &AgentId, job: &JobId) -> Result<bool, String> {
        self.seal_gate().pass();
        let mut w = self.w();
        w.sealed.push(job.to_string());
        Ok(w.snapshots.contains_key(job.as_str()))
    }
    fn diff(&self, _: &AgentId, job: &JobId) -> Result<Option<Changed>, String> {
        self.w().listing.push(job.to_string());
        self.gate().pass();
        let mut w = self.w();
        w.ended.push(job.to_string());
        if w.diff_fails {
            w.snapshots.remove(job.as_str());
            return Err("btrfs send: timed out after 120 s".into());
        }
        let too_many = w.too_many;
        Ok(w.snapshots
            .remove(job.as_str())
            .map(|paths| match too_many {
                true => Changed::TooMany,
                false => Changed::Paths(paths),
            }))
    }
    fn leftovers(&self) -> Result<Vec<(AgentId, JobId)>, String> {
        let mut w = self.w();
        if w.leftovers_fail > 0 {
            w.leftovers_fail -= 1;
            return Err("list checkpoints: Permission denied".into());
        }
        Ok(w.leftovers.clone())
    }
    fn discard(&self, _: &AgentId, job: &JobId) -> Result<(), String> {
        let mut w = self.w();
        w.discarded.push(job.to_string());
        w.snapshots.remove(job.as_str());
        Ok(())
    }
}

/// The proxy's log as a test sets it; `Err` reads as an unreadable journal. Records each window.
#[derive(Clone)]
struct Log(Arc<Mutex<Logged>>);

/// What `read` returns, and the windows asked for.
type Logged = (Result<String, String>, Vec<(u64, u64)>);

impl Default for Log {
    fn default() -> Self {
        Self(Arc::new(Mutex::new((Ok(String::new()), Vec::new()))))
    }
}

impl Log {
    fn set(&self, log: Result<&str, &str>) {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        l.0 = log.map(str::to_owned).map_err(str::to_owned);
    }
    fn windows(&self) -> Vec<(u64, u64)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).1.clone()
    }
}

impl EgressLog for Log {
    fn between(&self, since_ms: u64, until_ms: u64) -> Result<String, String> {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        l.1.push((since_ms, until_ms));
        l.0.clone()
    }
}

// ---- a rig: real registry, fake runner, fake clock ---------------------------------------------

struct Rig {
    jobs: Arc<Jobs>,
    store: Arc<EngineStore>,
    fake: Fake,
    clock: Arc<AtomicU64>,
    notes: Arc<Mutex<Vec<String>>>,
    egress: Log,
    root: PathBuf,
}

const FLAGS: [&str; 4] = ["--permission-mode", "acceptEdits", "--allowedTools", "Read"];

fn jobs_over(store: &Arc<EngineStore>, runner: impl JobRunner, root: &Path) -> Jobs {
    Jobs::new(
        store.clone(),
        store.clone(),
        runner,
        root.join("jobs"),
        FLAGS.map(str::to_owned).to_vec(),
    )
}

fn rig() -> Rig {
    let (store, root) = registry();
    with_store(store, Fake::default(), root)
}

/// A rig whose jobs start through the host-wide gate, under the returned pressure (idle at first).
fn gated(limits: Limits) -> (Rig, Load) {
    let (store, root) = registry();
    let load = Load::default();
    load.set(Some(IDLE));
    let gate = Some((limits, load.clone()));
    (build(store, Fake::default(), root, gate), load)
}

/// A registry with agents a1 and a2 running and p1 paused.
fn registry() -> (Arc<EngineStore>, PathBuf) {
    let root = tmp();
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    for (id, s) in [
        ("a1", State::Running),
        ("a2", State::Running),
        ("p1", State::Paused),
    ] {
        let _ = store.set_state(&agent(id), s);
    }
    (store, root)
}

fn with_store(store: Arc<EngineStore>, fake: Fake, root: PathBuf) -> Rig {
    build(store, fake, root, None)
}

/// Host pressure as a test sets it; `None` reads as an error.
#[derive(Clone, Default)]
struct Load(Arc<Mutex<Option<Pressure>>>);

impl Load {
    fn set(&self, p: Option<Pressure>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = p;
    }
}

impl HostLoad for Load {
    fn pressure(&self) -> Result<Pressure, PortError> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ok_or_else(|| PortError {
                op: "pressure",
                cause: "unreadable".into(),
            })
    }
}

const IDLE: Pressure = Pressure {
    load1: 0.2,
    cores: 4,
    cpu_some: 0.5,
    io_some: 0.0,
};
const HOT: Pressure = Pressure {
    load1: 0.2,
    cores: 4,
    cpu_some: 80.0,
    io_some: 0.0,
};

fn build(store: Arc<EngineStore>, fake: Fake, root: PathBuf, gate: Option<(Limits, Load)>) -> Rig {
    build_with(store, fake, root, gate, |j| j)
}

/// [`build`], with `extra` applied to the jobs before the clock and notes.
fn build_with(
    store: Arc<EngineStore>,
    fake: Fake,
    root: PathBuf,
    gate: Option<(Limits, Load)>,
    extra: impl FnOnce(Jobs) -> Jobs,
) -> Rig {
    let clock = Arc::new(AtomicU64::new(1_000_000));
    let notes = Arc::new(Mutex::new(Vec::new()));
    let (c, n) = (Arc::clone(&clock), Arc::clone(&notes));
    let egress = Log::default();
    let mut jobs = jobs_over(&store, fake.clone(), &root)
        .with_changes(fake.clone())
        .with_egress_log(egress.clone());
    if let Some((limits, load)) = gate {
        jobs = jobs.with_gate(limits, load);
    }
    let jobs = extra(jobs)
        .with_clock(move || c.load(Ordering::SeqCst))
        .with_notes(move |id, text| {
            let _ = n.lock().map(|mut v| v.push(format!("{id}: {text}")));
        });
    Rig {
        jobs: Arc::new(jobs),
        store,
        fake,
        clock,
        notes,
        egress,
        root,
    }
}

impl Rig {
    fn submit(&self, id: &str, body: &str) -> (u16, String) {
        let state = self.store.state(&agent(id)).ok().flatten();
        let r = self.jobs.submit(&agent(id), state, body.as_bytes());
        (r.status, r.body)
    }

    fn ok(&self, id: &str, prompt: &str) -> String {
        let (status, body) = self.submit(id, &format!(r#"{{"prompt":"{prompt}"}}"#));
        assert_eq!(status, 202, "{body}");
        field(&body, "job_id")
    }

    fn json(&self, route: Route, query: &str) -> (u16, String) {
        match self.jobs.handle(route, query) {
            Answer::Json(r) => (r.status, r.body),
            Answer::Output(b) => (200, String::from_utf8_lossy(&b).into_owned()),
        }
    }

    fn get(&self, id: &str, job: &str) -> String {
        self.json(Route::Get(agent(id), job_id(job)), "").1
    }

    fn state(&self, id: &str, job: &str) -> String {
        field(&self.get(id, job), "state")
    }

    fn reason(&self, id: &str, job: &str) -> String {
        field(&self.get(id, job), "queued_reason")
    }

    fn started(&self) -> Vec<String> {
        self.fake.w().starts.iter().map(|s| s.0.clone()).collect()
    }

    fn advance(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    /// Compare every queued job's changes, as the gateway's diff thread does.
    fn diff_all(&self) {
        while self.jobs.diff_next(Duration::ZERO) {}
    }

    /// Tick past the least time between marker-prompted probes.
    fn tick(&self) {
        self.advance(5_000);
        self.jobs.tick();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn job_id(s: &str) -> JobId {
    JobId::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

/// A string or bare field of our own flat JSON.
fn field(body: &str, name: &str) -> String {
    let rest = body
        .split_once(&format!("\"{name}\":"))
        .map(|(_, r)| r)
        .unwrap_or_else(|| panic!("no {name} in {body}"));
    match rest.strip_prefix('"') {
        Some(s) => s.split('"').next().unwrap_or_default().to_owned(),
        None => rest.split([',', '}']).next().unwrap_or_default().to_owned(),
    }
}

// ---- the supervisor and routes ---------------------------------------------------------------

#[test]
fn submit_validates_input_and_agent_state() {
    let r = rig();
    let big = "x".repeat(64 * 1024 + 1);
    for (body, want) in [
        ("", 400),
        ("not json", 400),
        ("[1]", 400),
        (r#"{"prompt":"hi""#, 400),
        (r#"{"prompt":7}"#, 400),
        (r#"{"prompt":""}"#, 400),
        (r#"{"prompt":"hi","extra":1}"#, 400),
        (r#"{"prompt":"hi","timeout_secs":0}"#, 400),
        (r#"{"prompt":"hi","timeout_secs":-5}"#, 400),
        (r#"{"prompt":"hi","timeout_secs":1.5}"#, 400),
        (r#"{"prompt":"hi","timeout_secs":"60"}"#, 400),
        (r#"{"prompt":"hi","timeout_secs":14401}"#, 400),
        (r#"{"prompt":"hi","idempotency_key":"a b"}"#, 400),
        (r#"{"prompt":"hi","idempotency_key":5}"#, 400),
        (&format!(r#"{{"prompt":"{big}"}}"#), 413),
    ] {
        assert_eq!(r.submit("a1", body).0, want, "{body:.60}");
    }
    assert_eq!(r.submit("p1", r#"{"prompt":"hi"}"#).0, 409);
    assert!(r
        .submit("p1", r#"{"prompt":"hi"}"#)
        .1
        .contains("resume it first"));
    assert_eq!(r.submit("zz", r#"{"prompt":"hi"}"#).0, 404);
    let (status, body) = r.submit("a1", r#"{"prompt":"hi","timeout_secs":14400}"#);
    assert_eq!((status, field(&body, "state")), (202, "queued".into()));
    assert_eq!(field(&body, "timeout_secs"), "14400");
    assert_eq!(field(&body, "started_ms"), "null");
    assert!(r.fake.w().starts.is_empty(), "nothing starts before a tick");
}

#[test]
fn one_job_at_a_time_through_to_success_with_output_kept() {
    let r = rig();
    let first = r.ok("a1", "one");
    let second = r.ok("a1", "two");
    let other = r.ok("a2", "elsewhere");
    r.jobs.tick();
    let started: Vec<String> = r.fake.w().starts.iter().map(|s| s.0.clone()).collect();
    assert_eq!(started.len(), 2, "one per agent: {started:?}");
    assert!(started.contains(&first) && started.contains(&other));
    assert_eq!(r.state("a1", &first), "running");
    assert_eq!(r.state("a1", &second), "queued");
    let (prompt, timeout, flags) = {
        let w = r.fake.w();
        let s = w.starts.iter().find(|s| s.0 == first).cloned();
        s.map(|s| (s.1, s.2, s.3)).unwrap_or_default()
    };
    assert_eq!((prompt.as_slice(), timeout), (&b"one"[..], 1800));
    assert_eq!(flags, FLAGS);
    // Running: the result is not there yet; the stream is read live.
    let out = |job: &str, q: &str| r.json(Route::Output(agent("a1"), job_id(job)), q);
    assert_eq!(out(&first, "").0, 409);
    assert_eq!(out(&first, "part=stream").1, "{\"type\":\"result\"}\n");
    assert_eq!(out(&first, "part=x").0, 400);
    r.tick();
    assert_eq!(r.state("a1", &second), "queued", "still one at a time");
    r.fake.set(&first, Probe::Exited(Some(0)));
    r.tick();
    let done = r.get("a1", &first);
    assert_eq!(field(&done, "state"), "succeeded");
    assert_eq!(field(&done, "exit_code"), "0");
    assert_ne!(field(&done, "finished_ms"), "null");
    assert_eq!(r.state("a1", &second), "queued", "started on the next tick");
    r.jobs.tick();
    assert_eq!(r.state("a1", &second), "running");
    // Kept on the host: readable however the VM is now.
    r.fake.w().start_fails = true;
    assert_eq!(out(&first, "").1, format!("result of {first} <script>"));
    assert_eq!(out(&second, "").0, 409);
    let list = r.json(Route::List(agent("a1")), "").1;
    assert!(
        list.find(&second) < list.find(&first),
        "newest first: {list}"
    );
    assert_eq!(r.json(Route::List(agent("zz")), "").0, 404);
}

#[test]
fn history_notes_carry_states_and_changed_paths_never_the_prompt() {
    let r = rig();
    let id = r.ok("a1", "SECRET-PROMPT");
    r.jobs.tick();
    r.fake.set(&id, Probe::Exited(Some(3)));
    r.tick();
    r.diff_all();
    let notes = r.notes.lock().map(|v| v.clone()).unwrap_or_default();
    assert_eq!(
        notes,
        [
            format!("a1: job {id} queued"),
            format!("a1: job {id} started"),
            format!("a1: job {id} failed (exit 3)"),
            format!("a1: job {id} changed 2 paths: src/main.rs src/.jobs"),
        ]
    );
}

#[test]
fn started_jobs_note_what_they_changed_and_drop_their_snapshot() {
    let r = rig();
    let done = r.ok("a1", "a");
    let queued = r.ok("a1", "b");
    r.jobs.tick();
    assert!(
        r.fake.w().snapshots.contains_key(&done),
        "taken before it ran"
    );
    let cancel = |job: &str| r.json(Route::Cancel(agent("a1"), job_id(job)), "");
    assert_eq!(cancel(&queued).0, 200);
    r.fake.set(&done, Probe::Exited(Some(0)));
    r.tick();
    assert_eq!(
        r.fake.w().sealed,
        std::slice::from_ref(&done),
        "end snapshot taken as it ends"
    );
    assert!(
        r.fake.w().ended.is_empty(),
        "compared off the supervisor's thread"
    );
    r.fake.w().start_fails = true;
    let unstarted = r.ok("a1", "c");
    r.jobs.tick();
    r.diff_all();
    assert!(!r.jobs.diff_next(Duration::ZERO), "queue drained");
    let w = r.fake.w();
    assert_eq!(w.sealed, [done.clone(), unstarted.clone()]);
    assert_eq!(w.ended, [done, unstarted], "a never-started job has none");
    assert!(w.snapshots.is_empty(), "every snapshot dropped");
}

/// The witness record and digest of a job's reply (ADR-029).
fn witness(r: &Rig, job: &str) -> (u16, String, String) {
    let (status, body) = r.json(Route::Witness(agent("a1"), job_id(job)), "");
    if status != 200 {
        return (status, body, String::new());
    }
    let parsed = rusty_json::Value::parse(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
    let text = |k: &str| {
        parsed
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("no {k} in {body}"))
            .to_owned()
    };
    (status, text("record"), text("sha256"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use rusty_sha2::{Hash, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn a_witness_comes_when_the_job_ends_and_its_digest_covers_the_record() {
    let r = rig();
    let id = r.ok("a1", "SECRET-PROMPT");
    assert_eq!(witness(&r, &id).0, 409, "queued");
    r.jobs.tick();
    assert_eq!(witness(&r, &id).0, 409, "running");
    r.egress.set(Ok(
        "ac-egress: allow 10.89.0.21 agent=a1 api.anthropic.com:443\n\
                     ac-egress: deny 10.89.0.21 agent=a1 evil.example:443: not on allowlist\n\
                     ac-egress: allow 10.89.0.22 agent=a2 crates.io:443\n",
    ));
    r.advance(7_000);
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    let (status, pending, _) = witness(&r, &id);
    assert_eq!(status, 200);
    assert!(pending.contains("\nchanges pending\n"), "{pending}");
    r.diff_all();
    let (_, record, digest) = witness(&r, &id);
    assert_eq!(digest, sha256_hex(record.as_bytes()));
    assert!(record.starts_with(&format!(
        "agent_cloud.witness v1\nagent a1\njob {id}\nstate succeeded\nexit_code 0\n"
    )));
    assert!(
        record.contains("\nchanges listed 4\nchanged .job-j.done\nchanged .jobs/j/prompt.txt\nchanged src/.jobs\nchanged src/main.rs\n"),
        "{record}"
    );
    assert!(
        record.ends_with("egress journal 2\negress_allow api.anthropic.com:443 1\negress_deny evil.example:443 1\n"),
        "{record}"
    );
    for agent_text in ["SECRET-PROMPT", "result of", "<script>", "crates.io"] {
        assert!(!record.contains(agent_text), "{agent_text} in {record}");
    }
    let windows = r.egress.windows();
    let job = r.get("a1", &id);
    let window = (
        field(&job, "started_ms").parse().unwrap_or(0),
        field(&job, "finished_ms").parse().unwrap_or(0),
    );
    assert!(
        windows.iter().all(|w| *w == window),
        "{windows:?} vs {window:?}"
    );
    assert_eq!(
        witness(&r, &id).2,
        digest,
        "the same facts, the same digest"
    );
    r.egress.set(Err("journalctl: no such unit"));
    let (_, blind, other) = witness(&r, &id);
    assert!(blind.ends_with("\negress unavailable\n"), "{blind}");
    assert_ne!(other, digest);
}

#[test]
fn a_witness_says_what_the_compare_could_not_list() {
    let r = rig();
    r.fake.w().diff_fails = true;
    let failed = r.ok("a1", "a");
    r.jobs.tick();
    r.fake.set(&failed, Probe::Exited(Some(1)));
    r.tick();
    r.diff_all();
    assert!(witness(&r, &failed).1.contains("\nchanges failed\n"));
    r.fake.w().diff_fails = false;
    r.fake.w().too_many = true;
    let many = r.ok("a1", "b");
    r.jobs.tick();
    r.fake.set(&many, Probe::Exited(Some(0)));
    r.tick();
    r.diff_all();
    assert!(witness(&r, &many).1.contains("\nchanges too_many\n"));
    let never = r.ok("a1", "c");
    assert_eq!(
        r.json(Route::Cancel(agent("a1"), job_id(&never)), "").0,
        200
    );
    let (_, record, _) = witness(&r, &never);
    assert!(
        record.contains("\nstarted_ms -\n")
            && record.ends_with("\nchanges none\negress journal 0\n"),
        "{record}"
    );
    assert_eq!(
        r.json(Route::Witness(agent("a1"), job_id("00000000000000ff")), "")
            .0,
        404
    );
    // Review of PR #41: a failed start snapshot means no compare will run; not `pending` forever.
    r.fake.w().too_many = false;
    r.fake.w().begin_fails = true;
    let blind = r.ok("a1", "d");
    r.jobs.tick();
    r.fake.set(&blind, Probe::Exited(Some(0)));
    r.tick();
    r.diff_all();
    assert!(witness(&r, &blind).1.contains("\nchanges failed\n"));
}

/// Issue #26 review: a job whose listing is over the cap (a few hundred thousand files) still gets
/// a history line saying it changed too many paths to list, so it cannot hide what it did by
/// making many files. Red at 4c674da, where the over-cap listing was an error and only logged.
#[test]
fn a_listing_over_the_cap_is_noted_as_too_many() {
    let r = rig();
    let id = r.ok("a1", "make a million files");
    r.jobs.tick();
    r.fake.w().too_many = true;
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    r.diff_all();
    let notes = r.notes.lock().map(|v| v.clone()).unwrap_or_default();
    assert!(
        notes.contains(&format!("a1: job {id} changed too many paths to list")),
        "{notes:?}"
    );
}

/// Issue #26 review: a listing that fails (a `btrfs send` that a job's millions of files pushed
/// past its timeout) still gets a history line, so a job cannot hide what it did by making the
/// listing fail. The error itself (host paths, btrfs text) stays in the journal. Red at 055b803,
/// where a failed listing was only logged.
#[test]
fn a_failed_listing_is_noted() {
    let r = rig();
    let id = r.ok("a1", "make the listing time out");
    r.jobs.tick();
    r.fake.w().diff_fails = true;
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    r.diff_all();
    let notes = r.notes.lock().map(|v| v.clone()).unwrap_or_default();
    let last = notes.last().cloned().unwrap_or_default();
    assert_eq!(last, format!("a1: job {id} changes could not be listed"));
}

#[test]
fn change_notes_leave_out_the_runner_and_are_capped() {
    let id = job_id("j1");
    let paths = |v: &[&str]| v.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        jobs::change_note(
            &id,
            &paths(&[".jobs", ".jobs/j1/stream.jsonl", ".job-j1.done"])
        ),
        "job j1 changed no paths"
    );
    assert_eq!(
        jobs::change_note(&id, &paths(&["a/.job-x", r"b\ c"])),
        r"job j1 changed 2 paths: a/.job-x b\ c"
    );
    let many: Vec<String> = (0..1000).map(|i| format!("dir/file{i:04}")).collect();
    let note = jobs::change_note(&id, &many);
    assert!(note.len() <= "job j1 changed 1000 paths:".len() + jobs::CHANGE_NOTE_CAP + 20);
    assert!(note.starts_with("job j1 changed 1000 paths: dir/file0000 dir/file0001 "));
    let shown = note.matches("dir/file").count();
    assert!(
        note.ends_with(&format!(" (and {} more)", 1000 - shown)),
        "{note}"
    );
}

/// Claude Code's churn under the root's `.claude` goes after the job's real changes, so the cap cuts
/// it, not them (#1624).
#[test]
fn change_notes_list_real_changes_before_claude_churn() {
    let id = job_id("j1");
    let mut paths: Vec<String> = (0..150)
        .map(|i| format!(".claude/projects/-workspace/s{i:03}.jsonl"))
        .collect();
    paths.insert(40, "src/main.rs".to_owned());
    paths.insert(90, "repo/.claude/settings.json".to_owned());
    paths.push("README.md".to_owned());
    let note = jobs::change_note(&id, &paths);
    assert!(
        note.starts_with(
            "job j1 changed 153 paths: src/main.rs repo/.claude/settings.json README.md \
             .claude/projects/-workspace/s000.jsonl "
        ),
        "{note}"
    );
    let shown = note.matches(".jsonl").count();
    assert!(shown < 150, "{note}");
    assert!(
        note.ends_with(&format!(" (and {} more)", 150 - shown)),
        "{note}"
    );
    assert_eq!(
        jobs::change_note(&id, &[".claude".to_owned(), "a".to_owned()]),
        "job j1 changed 2 paths: a .claude"
    );
}

/// Wait up to 5 s for `done`; whether it came.
fn within_5s(done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Issue #26: listing what a job changed costs as much as the job made (an agent can make 10^6
/// empty files), so it must not run on the supervisor's thread. While a1's listing is stuck, a2's
/// job still times out on the next tick. Red when `transition` lists the changes inline, as on
/// 9368efb: the first tick never returns, so the second never comes.
#[test]
fn a_stuck_change_listing_does_not_stall_other_agents_jobs() {
    let r = Arc::new(rig());
    let slow = r.ok("a1", "make a million files");
    let (_, body) = r.submit("a2", r#"{"prompt":"x","timeout_secs":20}"#);
    let other = field(&body, "job_id");
    r.jobs.tick();
    r.fake.gate().hold();
    r.fake.set(&slow, Probe::Exited(Some(0)));
    let supervisor = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || {
            r.tick();
            r.advance(21_000);
            r.jobs.tick();
        })
    };
    let timed_out = within_5s(|| r.state("a2", &other) == "timed_out");
    let seen = r.get("a2", &other);
    let differ = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.diff_all())
    };
    r.fake.gate().release();
    let _ = (supervisor.join(), differ.join());
    assert!(timed_out, "a2's job while a1's listing was stuck: {seen}");
    assert_eq!(r.state("a1", &slow), "succeeded");
    let notes = r.notes.lock().map(|v| v.clone()).unwrap_or_default();
    assert!(
        notes.contains(&format!(
            "a1: job {slow} changed 2 paths: src/main.rs src/.jobs"
        )),
        "noted once listed: {notes:?}"
    );
}

/// Issue #26: a forced pause or destroy interrupts the agent's job under the lifecycle lock, so
/// the interrupt must return without listing the job's changes, or every lifecycle call and the
/// watchdog wait for it. Red when the listing runs inside `interrupt`, as on 9368efb.
#[test]
fn interrupt_returns_while_the_change_listing_is_stuck() {
    let r = Arc::new(rig());
    let running = r.ok("a1", "make a million files");
    r.jobs.tick();
    r.fake.gate().hold();
    let lifecycle = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.jobs.interrupt(&agent("a1")))
    };
    let returned = within_5s(|| lifecycle.is_finished());
    r.fake.gate().release();
    let _ = lifecycle.join();
    assert!(returned, "interrupt waited for the change listing");
    assert_eq!(r.state("a1", &running), "interrupted");
    assert_eq!(
        r.fake.w().sealed,
        std::slice::from_ref(&running),
        "end snapshot taken before the VM goes"
    );
    r.diff_all();
    assert_eq!(r.fake.w().ended, [running]);
}

/// A purge deletes the snapshots a compare reads, and btrfs refuses to delete one that `send`
/// reads. So while one of the agent's compares runs the purge is refused (409, nothing changed),
/// and while the purge runs the agent's queued compares wait; other agents' do not. Red if the
/// route purges without holding the agent's compares (`vacate` before this fix).
#[test]
fn a_purge_waits_for_no_listing_and_holds_the_agents_queue() {
    let r = Arc::new(rig());
    let addr = serve(&r);
    let end = |agent: &str| {
        let id = r.ok(agent, "x");
        r.jobs.tick();
        r.fake.set(&id, Probe::Exited(Some(0)));
        r.tick();
        id
    };
    let first = end("a1");
    r.fake.gate().hold();
    let differ = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.jobs.diff_next(Duration::ZERO))
    };
    assert!(
        within_5s(|| !r.fake.w().listing.is_empty()),
        "a1's compare began"
    );
    let (status, _, body) = request(
        addr,
        "DELETE",
        "/api/v1/agents/a1?purge=true&force=true",
        "",
    );
    r.fake.gate().release();
    let _ = differ.join();
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("still being listed"), "{body}");
    assert_eq!(
        r.store.state(&agent("a1")).ok().flatten(),
        Some(State::Running)
    );
    assert_eq!(r.fake.w().ended, std::slice::from_ref(&first));
    // Held: a1's queued compare waits out the purge, a2's runs.
    let (held, other) = (end("a1"), end("a2"));
    assert!(r.jobs.hold(&agent("a1")));
    r.diff_all();
    assert_eq!(r.fake.w().ended, [first.clone(), other.clone()]);
    r.jobs.release(&agent("a1"));
    r.diff_all();
    assert_eq!(r.fake.w().ended, [first, other, held]);
}

/// Issue #31: a cancel takes the end snapshot on its own thread after the job's record says it
/// ended. Until that snapshot exists the agent's next job must not start (its writes would land
/// in the cancelled job's note) and a purge must not begin (it would delete the snapshot as it is
/// made). Red when only the record decides, as on e1822aa.
#[test]
fn a_cancel_still_sealing_keeps_the_agents_next_job_and_purge_waiting() {
    let r = Arc::new(rig());
    let first = r.ok("a1", "x");
    let next = r.ok("a1", "y");
    r.jobs.tick();
    assert_eq!(r.state("a1", &first), "running");
    r.fake.seal_gate().hold();
    let canceller = {
        let r = Arc::clone(&r);
        let first = first.clone();
        std::thread::spawn(move || r.json(Route::Cancel(agent("a1"), job_id(&first)), ""))
    };
    assert!(within_5s(|| r.state("a1", &first) == "cancelled"));
    r.advance(60_000);
    r.jobs.tick();
    let waiting = r.state("a1", &next);
    let held = r.jobs.hold(&agent("a1"));
    r.fake.seal_gate().release();
    let _ = canceller.join();
    assert_eq!(waiting, "queued", "started before the end snapshot existed");
    assert!(
        !held,
        "a purge began while the end snapshot was being taken"
    );
    r.jobs.tick();
    assert_eq!(r.state("a1", &next), "running", "starts once sealed");
}

/// Issue #31: a job that ends while its agent is held for a purge takes no end snapshot, which
/// the purge would race; its compare waits behind the hold instead.
#[test]
fn a_job_ending_during_a_purge_takes_no_end_snapshot() {
    let r = rig();
    let id = r.ok("a1", "x");
    r.jobs.tick();
    assert!(r.jobs.hold(&agent("a1")));
    r.jobs.interrupt(&agent("a1"));
    assert_eq!(r.state("a1", &id), "interrupted");
    assert!(
        r.fake.w().sealed.is_empty(),
        "end snapshot taken under a purge"
    );
    r.diff_all();
    assert!(r.fake.w().ended.is_empty(), "compare ran during the purge");
    r.jobs.release(&agent("a1"));
    r.diff_all();
    assert_eq!(r.fake.w().ended, [id]);
}

/// Issue #26 follow-up: change listings take turns per agent, so an agent with many large
/// listings queued (a btrfs send takes about 44 s per million files) cannot delay another agent's
/// note, or keep that agent's snapshots on disk, behind all of its own.
#[test]
fn change_listings_take_turns_per_agent() {
    let r = rig();
    let end = |agent: &str| {
        let id = r.ok(agent, "x");
        r.jobs.tick();
        r.fake.set(&id, Probe::Exited(Some(0)));
        r.tick();
        id
    };
    let ones: Vec<String> = (0..3).map(|_| end("a1")).collect();
    let two = end("a2");
    r.diff_all();
    assert_eq!(
        r.fake.w().ended,
        [ones[0].clone(), two, ones[1].clone(), ones[2].clone()],
        "a2's one listing runs before a1's second"
    );
}

/// PR #33 review: the turns repeat, so an agent's older listings still come before a later
/// agent's later ones: [a1, a1, a1, a2, a2, a2] lists a1, a2, a1, a2, a1, a2.
#[test]
fn change_listings_alternate_over_several_turns() {
    let r = rig();
    let end = |agent: &str| {
        let id = r.ok(agent, "x");
        r.jobs.tick();
        r.fake.set(&id, Probe::Exited(Some(0)));
        r.tick();
        id
    };
    let ones: Vec<String> = (0..3).map(|_| end("a1")).collect();
    let twos: Vec<String> = (0..3).map(|_| end("a2")).collect();
    r.diff_all();
    let turns: Vec<String> = ones
        .into_iter()
        .zip(twos)
        .flat_map(|(one, two)| [one, two])
        .collect();
    assert_eq!(r.fake.w().ended, turns);
}

/// PR #33 review (Codex): a job queued while another agent's listing runs gets the next turn: it
/// waits for that listing only, not for another of that agent's queued ones.
#[test]
fn a_listing_queued_during_another_agents_gets_the_next_turn() {
    let r = Arc::new(rig());
    let end = |agent: &str| {
        let id = r.ok(agent, "x");
        r.jobs.tick();
        r.fake.set(&id, Probe::Exited(Some(0)));
        r.tick();
        id
    };
    let ones: Vec<String> = (0..3).map(|_| end("a1")).collect();
    r.fake.gate().hold();
    let differ = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.jobs.diff_next(Duration::ZERO))
    };
    assert!(
        within_5s(|| !r.fake.w().listing.is_empty()),
        "a1's first listing began"
    );
    let two = end("a2");
    r.fake.gate().release();
    let _ = differ.join();
    r.diff_all();
    assert_eq!(
        r.fake.w().ended,
        [ones[0].clone(), two, ones[1].clone(), ones[2].clone()]
    );
}

/// Issue #26: compares still queued when the gateway stopped are queued again by the next
/// gateway's first tick, so their snapshots do not stay until a purge. A job still running keeps
/// its start snapshot. A job that tick ends (its agent stopped with the host) is sealed first and
/// noted once. A guard, not a regression test: the race it rules out needed the sweep on another
/// thread, beside the reconcile.
#[test]
fn leftovers_are_compared_after_the_first_ticks_reconcile() {
    let r = rig();
    let (interrupted, running) = (r.ok("a1", "x"), r.ok("a2", "y"));
    r.jobs.tick();
    let fake = r.fake.clone();
    let mut r = r;
    let root = std::mem::take(&mut r.root);
    drop(r);
    // The host restarts: a1's VM is gone, a2 is running again, and an ended job's snapshots
    // were left behind by the stopped gateway.
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let _ = store.set_state(&agent("a1"), State::Paused);
    let gone = job_id("00000000000000aa");
    fake.w()
        .snapshots
        .insert(gone.to_string(), vec!["old".into()]);
    fake.w().leftovers = vec![
        (agent("a1"), job_id(&interrupted)),
        (agent("a2"), job_id(&running)),
        (agent("a2"), gone.clone()),
    ];
    let r = with_store(store, fake, root);
    r.jobs.tick();
    assert_eq!(r.state("a1", &interrupted), "interrupted");
    r.diff_all();
    let w = r.fake.w();
    assert_eq!(
        w.sealed,
        std::slice::from_ref(&interrupted),
        "sealed before any compare"
    );
    assert!(
        !w.ended.contains(&running),
        "a running job keeps its snapshot"
    );
    assert!(w.snapshots.contains_key(&running));
    assert!(w.ended.contains(&gone.to_string()));
    drop(w);
    let notes = r.notes.lock().map(|v| v.clone()).unwrap_or_default();
    let noted = notes
        .iter()
        .filter(|n| n.starts_with(&format!("a1: job {interrupted} changed")))
        .count();
    assert_eq!(noted, 1, "{notes:?}");
    assert!(notes.contains(&"a2: job 00000000000000aa changed 1 path: old".to_owned()));
}

/// A job a caller ends while the first tick sweeps leftovers is this run's: its own transition
/// seals and queues it, so the sweep leaves it alone. Red when the sweep queues every ended job
/// (ce9eec6): the job is compared twice, and had the cancel still been taking its end snapshot,
/// the sweep's compare would have deleted its start one and lost the note.
#[test]
fn the_sweep_leaves_jobs_ended_in_this_run() {
    let r = rig();
    let id = r.ok("a1", "x");
    r.jobs.tick();
    let fake = r.fake.clone();
    let mut r = r;
    let root = std::mem::take(&mut r.root);
    drop(r);
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let r = with_store(store, fake, root);
    let (status, body) = r.json(Route::Cancel(agent("a1"), job_id(&id)), "");
    assert_eq!(status, 200, "{body}");
    r.fake.w().leftovers = vec![(agent("a1"), job_id(&id))];
    r.jobs.tick();
    r.diff_all();
    assert_eq!(r.fake.w().ended, std::slice::from_ref(&id), "compared once");
}

/// A host reboot leaves a1's job recorded running with no VM. A resume that comes after READY
/// but before the supervisor's first tick (as `post-reboot-check.sh` does) must find the job
/// already interrupted, and its end snapshot taken before the VM boots, so the note holds only
/// the job's own changes. Red at 4c674da, which ended such jobs only on the first tick: the job
/// stayed `running`, then failed once probed, and was sealed after the resumed agent wrote.
#[test]
fn a_resume_before_the_first_tick_finds_the_job_interrupted_and_sealed() {
    let r = rig();
    let id = r.ok("a1", "x");
    r.jobs.tick();
    let (fake, mut r) = (r.fake.clone(), r);
    let root = std::mem::take(&mut r.root);
    drop(r);
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let _ = store.set_state(&agent("a1"), State::Paused);
    let r = with_store(store, fake, root);
    r.jobs.startup();
    let addr = serve(&r);
    assert_eq!(r.state("a1", &id), "interrupted", "ended before READY");
    assert!(r.fake.w().sealed.is_empty(), "no host command before READY");
    let (status, _, body) = request(addr, "POST", "/api/v1/agents/a1/resume", "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        r.fake.w().sealed,
        std::slice::from_ref(&id),
        "sealed before it boots"
    );
    r.fake.set(&id, Probe::Gone);
    r.tick();
    r.diff_all();
    assert_eq!(r.state("a1", &id), "interrupted");
    assert_eq!(r.fake.w().sealed, std::slice::from_ref(&id), "sealed once");
    assert_eq!(r.fake.w().ended, std::slice::from_ref(&id), "compared once");
}

/// The clock can go back across a restart (a wrong RTC fixed by NTP). Leftovers of the earlier
/// run must still be compared, so the sweep cannot tell "this run's" jobs by time. Red at
/// 4c674da, which skipped jobs whose `finished_ms` was not before this run's start.
#[test]
fn leftovers_are_compared_when_the_clock_went_back() {
    let r = rig();
    let id = r.ok("a1", "x");
    r.jobs.tick();
    r.advance(1_000_000);
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    assert_eq!(r.state("a1", &id), "succeeded");
    let (fake, mut r) = (r.fake.clone(), r);
    let root = std::mem::take(&mut r.root);
    drop(r);
    // Stopped with the compare queued; the new run's clock starts 1000 s earlier.
    fake.w().leftovers = vec![(agent("a1"), job_id(&id))];
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let r = with_store(store, fake, root);
    r.jobs.tick();
    r.diff_all();
    assert_eq!(r.fake.w().ended, std::slice::from_ref(&id));
}

/// A sweep whose listing fails is retried on the next tick rather than given up, and the
/// leftovers it then finds are compared once; a job this run ended meanwhile is still left to
/// its own seal. Red at a2ee05a, where a failed sweep was never retried.
#[test]
fn a_failed_leftover_sweep_is_retried_on_the_next_tick() {
    let r = rig();
    let gone = job_id("00000000000000bb");
    {
        let mut w = r.fake.w();
        w.leftovers_fail = 1;
        w.snapshots.insert(gone.to_string(), vec!["old".into()]);
        w.leftovers = vec![(agent("a2"), gone.clone())];
    }
    let id = r.ok("a1", "x");
    r.jobs.tick();
    r.diff_all();
    assert!(r.fake.w().ended.is_empty(), "the first sweep failed");
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.fake.w().leftovers.push((agent("a1"), job_id(&id)));
    r.tick();
    r.diff_all();
    r.tick();
    r.diff_all();
    let ended = r.fake.w().ended.clone();
    assert_eq!(
        ended.iter().filter(|j| **j == gone.to_string()).count(),
        1,
        "{ended:?}"
    );
    assert_eq!(ended.iter().filter(|j| **j == id).count(), 1, "{ended:?}");
}

#[test]
fn timeout_kills_and_marks_timed_out() {
    let r = rig();
    let id = r.ok("a1", "sleep");
    let (_, body) = r.submit("a1", r#"{"prompt":"x","timeout_secs":20}"#);
    let short = field(&body, "job_id");
    r.jobs.tick();
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    r.jobs.tick();
    assert_eq!(r.state("a1", &short), "running");
    r.advance(19_000);
    r.jobs.tick();
    assert_eq!(r.state("a1", &short), "running");
    r.advance(2_000);
    r.jobs.tick();
    let j = r.get("a1", &short);
    assert_eq!(field(&j, "state"), "timed_out");
    assert_eq!(field(&j, "reason"), "killed after 20 s");
    assert_eq!(r.fake.w().kills, std::slice::from_ref(&short));
    // A kill that fails leaves the job running, to be retried.
    let id3 = r.ok("a1", "z");
    r.jobs.tick();
    r.fake.w().kill_fails = true;
    r.advance(1_800_001);
    r.jobs.tick();
    assert_eq!(r.state("a1", &id3), "running");
    r.fake.w().kill_fails = false;
    r.jobs.tick();
    assert_eq!(r.state("a1", &id3), "timed_out");
}

#[test]
fn cancel_queued_running_and_finished() {
    let r = rig();
    let running = r.ok("a1", "a");
    let queued = r.ok("a1", "b");
    r.jobs.tick();
    let cancel = |job: &str| r.json(Route::Cancel(agent("a1"), job_id(job)), "");
    let (status, body) = cancel(&queued);
    assert_eq!((status, field(&body, "state")), (200, "cancelled".into()));
    assert!(
        r.fake.w().kills.is_empty(),
        "a queued job has nothing to kill"
    );
    r.fake.w().kill_fails = true;
    assert_eq!(cancel(&running).0, 500);
    assert_eq!(r.state("a1", &running), "running");
    r.fake.w().kill_fails = false;
    assert_eq!(field(&cancel(&running).1, "state"), "cancelled");
    assert_eq!(r.fake.w().kills, std::slice::from_ref(&running));
    assert_eq!(cancel(&running).0, 409);
    assert_eq!(cancel("0000000000000000").0, 404);
}

/// Agent a1 on the desktop image; every other agent without a record.
struct DesktopA1;

impl Images for DesktopA1 {
    fn image(&self, id: &AgentId) -> Result<Option<ac_domain::ImageRef>, PortError> {
        Ok((id.as_str() == "a1").then(desktop_image))
    }
    fn set_image(&self, _: &AgentId, _: Option<&ac_domain::ImageRef>) -> Result<(), PortError> {
        Ok(())
    }
}

fn desktop_image() -> ac_domain::ImageRef {
    ac_domain::ImageRef::parse("localhost/agent-desktop:dev").unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn desktop_tools_reach_only_jobs_of_desktop_agents() {
    let allowlist = [("desktop".to_owned(), desktop_image())]
        .into_iter()
        .collect();
    let tools =
        jobs::DesktopTools::from_settings(Some("Bash(xdotool:*)"), Some("desktop"), &allowlist);
    let Ok(Some(tools)) = tools else {
        panic!("{tools:?}")
    };
    let (store, root) = registry();
    let r = build_with(store, Fake::default(), root, None, |j| {
        j.with_desktop_tools(tools, Arc::new(DesktopA1))
    });
    let on_desktop = r.ok("a1", "a");
    let on_shell = r.ok("a2", "b");
    r.jobs.tick();
    let starts = r.fake.w().starts.clone();
    let flags = |job: &str| {
        starts
            .iter()
            .find(|s| s.0 == job)
            .map(|s| s.3.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        flags(&on_desktop).last().map(String::as_str),
        Some("Bash(xdotool:*)")
    );
    assert!(
        !flags(&on_shell).iter().any(|f| f.contains("xdotool")),
        "{:?}",
        flags(&on_shell)
    );
    assert!(!flags(&on_shell).is_empty(), "both started");
}

#[test]
fn vanished_runner_bad_exit_code_log_failures_and_failed_start_fail_the_job() {
    let r = rig();
    let gone = r.ok("a1", "a");
    r.jobs.tick();
    r.fake.set(&gone, Probe::Gone);
    r.tick();
    let j = r.get("a1", &gone);
    assert_eq!(field(&j, "state"), "failed");
    assert_eq!(field(&j, "reason"), "runner ended without an exit code");
    let garbled = r.ok("a1", "b");
    r.jobs.tick();
    r.fake.set(&garbled, Probe::Exited(None));
    r.tick();
    assert_eq!(
        field(&r.get("a1", &garbled), "reason"),
        "unreadable exit code"
    );
    let capped = r.ok("a1", "d");
    r.jobs.tick();
    r.fake.set(&capped, Probe::Capped);
    r.tick();
    let j = r.get("a1", &capped);
    assert_eq!(field(&j, "state"), "failed");
    assert_eq!(field(&j, "reason"), jobs::CAPPED);
    let unlogged = r.ok("a1", "e");
    r.jobs.tick();
    r.fake.set(&unlogged, Probe::LogFailed);
    r.tick();
    let j = r.get("a1", &unlogged);
    assert_eq!(field(&j, "state"), "failed");
    assert_eq!(field(&j, "reason"), jobs::LOG_FAILED);
    r.fake.w().start_fails = true;
    let unstarted = r.ok("a1", "c");
    r.jobs.tick();
    let j = r.get("a1", &unstarted);
    assert_eq!(field(&j, "state"), "failed");
    assert_eq!(field(&j, "reason"), "start failed: no VM");
}

#[test]
fn queue_is_bounded_per_agent() {
    let r = rig();
    let _running = r.ok("a1", "first");
    r.jobs.tick();
    for i in 0..jobs::MAX_QUEUE {
        r.ok("a1", &format!("q{i}"));
    }
    let (status, body) = r.submit("a1", r#"{"prompt":"one too many"}"#);
    assert_eq!(status, 429, "{body}");
    r.ok("a2", "other agents are unaffected");
}

#[test]
fn idempotency_key_returns_the_existing_job() {
    let r = rig();
    let body = r#"{"prompt":"p","idempotency_key":"ci:42"}"#;
    let (s1, b1) = r.submit("a1", body);
    let (s2, b2) = r.submit("a1", r#"{"prompt":"different","idempotency_key":"ci:42"}"#);
    assert_eq!((s1, s2), (202, 200));
    assert_eq!(field(&b1, "job_id"), field(&b2, "job_id"));
    assert_eq!(field(&b2, "idempotency_key"), "ci:42");
    assert_eq!(
        r.json(Route::List(agent("a1")), "")
            .1
            .matches("job_id")
            .count(),
        1
    );
    let (s3, b3) = r.submit("a2", body);
    assert_eq!(s3, 202, "keys are per agent");
    assert_ne!(field(&b3, "job_id"), field(&b1, "job_id"));
    let (s4, _) = r.submit("a1", r#"{"prompt":"p","idempotency_key":"ci:43"}"#);
    assert_eq!(s4, 202);
}

#[test]
fn stopped_agent_interrupts_running_and_cancels_queued() {
    let r = rig();
    let running = r.ok("a1", "a");
    let queued = r.ok("a1", "b");
    let other = r.ok("a2", "c");
    r.jobs.tick();
    assert!(r.jobs.busy(&agent("a1")));
    r.jobs.interrupt(&agent("a1"));
    assert_eq!(
        r.fake.w().kills,
        std::slice::from_ref(&running),
        "killed before its VM goes"
    );
    assert_eq!(r.state("a1", &running), "interrupted");
    assert_eq!(r.state("a1", &queued), "cancelled");
    assert!(!r.jobs.busy(&agent("a1")));
    // Startup reconcile: a2's VM is gone (host reboot).
    let _ = r.store.set_state(&agent("a2"), State::Paused);
    r.jobs.reconcile();
    let j = r.get("a2", &other);
    assert_eq!(field(&j, "state"), "interrupted");
    assert_eq!(field(&j, "reason"), "agent is not running");
    assert_eq!(
        r.fake.w().kills.len(),
        1,
        "no kill for an agent without a VM"
    );
}

const CRED: &str = "LEL-SECRET-token.42";

#[test]
fn a_credential_reaches_its_job_only_and_is_kept_nowhere() {
    let r = rig();
    let body = format!(r#"{{"prompt":"go","credential":"{CRED}"}}"#);
    let (status, reply) = r.submit("a1", &body);
    assert_eq!(status, 202, "{reply}");
    assert!(!reply.contains(CRED), "{reply}");
    let id = field(&reply, "job_id");
    let plain = r.ok("a2", "no secret");
    r.fake.w().echo = format!(" leaked {CRED} twice {CRED}");
    r.jobs.tick();
    let handed = r.fake.w().credentials.clone();
    assert!(
        handed.contains(&(id.clone(), Some(CRED.to_owned()))),
        "{handed:?}"
    );
    assert!(handed.contains(&(plain.clone(), None)), "{handed:?}");
    // The live stream is redacted.
    let live = r
        .json(Route::Output(agent("a1"), job_id(&id)), "part=stream")
        .1;
    assert!(
        !live.contains(CRED) && live.contains("[credential redacted]"),
        "{live}"
    );
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    assert_eq!(r.state("a1", &id), "succeeded");
    // Nothing on the host holds it: registry, job copies, notes, replies.
    for p in walk(&r.root) {
        let b = std::fs::read(&p).unwrap_or_default();
        assert!(
            !b.windows(CRED.len()).any(|w| w == CRED.as_bytes()),
            "{}",
            p.display()
        );
    }
    let result = r.json(Route::Output(agent("a1"), job_id(&id)), "").1;
    assert!(
        result.contains("leaked [credential redacted] twice [credential redacted]"),
        "{result}"
    );
    let notes = r.notes.lock().map(|v| v.join("\n")).unwrap_or_default();
    assert!(!notes.contains(CRED), "{notes}");
    assert!(!r.json(Route::List(agent("a1")), "").1.contains(CRED));
}

#[test]
fn bad_credentials_are_refused() {
    let r = rig();
    for body in [
        r#"{"prompt":"go","credential":""}"#,
        r#"{"prompt":"go","credential":"has space"}"#,
        r#"{"prompt":"go","credential":42}"#,
    ] {
        let (status, reply) = r.submit("a1", body);
        assert_eq!(status, 400, "{body}: {reply}");
    }
    let long = "x".repeat(4097);
    assert_eq!(
        r.submit("a1", &format!(r#"{{"prompt":"go","credential":"{long}"}}"#))
            .0,
        400
    );
}

#[test]
fn a_restart_before_the_start_fails_the_job_instead_of_starting_it_bare() {
    let r = rig();
    let busy = r.ok("a1", "first");
    let (_, reply) = r.submit("a1", &format!(r#"{{"prompt":"go","credential":"{CRED}"}}"#));
    let queued = field(&reply, "job_id");
    r.jobs.tick();
    let mut r = r;
    let root = std::mem::take(&mut r.root);
    let fake = r.fake.clone();
    drop(r);
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let r = with_store(store, fake, root);
    r.fake.set(&busy, Probe::Exited(Some(0)));
    r.tick();
    r.jobs.tick();
    assert_eq!(r.state("a1", &queued), "failed");
    assert!(r.get("a1", &queued).contains("credential was lost"));
    assert!(!r.started().contains(&queued), "never started without it");
}

#[test]
fn ending_a_job_any_way_removes_its_credential_file() {
    // Timeout and cancel go through kill (which removes the file); a vanished runner too.
    let r = rig();
    let body = format!(r#"{{"prompt":"go","credential":"{CRED}","timeout_secs":10}}"#);
    let timed = field(&r.submit("a1", &body).1, "job_id");
    let body = format!(r#"{{"prompt":"go","credential":"{CRED}"}}"#);
    let cancelled = field(&r.submit("a2", &body).1, "job_id");
    r.jobs.tick();
    let _ = r.json(Route::Cancel(agent("a2"), job_id(&cancelled)), "");
    r.advance(11_000);
    r.jobs.tick();
    let gone = field(
        &r.submit("a1", &format!(r#"{{"prompt":"go","credential":"{CRED}"}}"#))
            .1,
        "job_id",
    );
    r.jobs.tick();
    r.fake.set(&gone, Probe::Gone);
    r.fake.w().status.insert(gone.clone(), Probe::Gone);
    r.tick();
    let kills = r.fake.w().kills.clone();
    for job in [&timed, &cancelled, &gone] {
        assert!(kills.contains(job), "{job} not cleaned: {kills:?}");
    }
    assert_eq!(r.state("a1", &timed), "timed_out");
    assert_eq!(r.state("a2", &cancelled), "cancelled");
    assert_eq!(r.state("a1", &gone), "failed");
}

/// Review of PR #41: a start that fails (a step under `set -e`, or the exec timeout) may leave the
/// credential file in the guest with no window to remove it, so the gateway runs the kill.
#[test]
fn a_failed_start_with_a_credential_runs_the_kill_that_removes_it() {
    let r = rig();
    r.fake.w().start_fails = true;
    let plain = r.ok("a1", "plain");
    r.jobs.tick();
    let body = format!(r#"{{"prompt":"go","credential":"{CRED}"}}"#);
    let secret = field(&r.submit("a2", &body).1, "job_id");
    r.jobs.tick();
    assert_eq!(r.state("a1", &plain), "failed");
    assert_eq!(r.state("a2", &secret), "failed");
    assert_eq!(
        r.fake.w().kills,
        [secret],
        "only the job that had a credential"
    );
}

#[test]
fn restart_reattaches_without_starting_again() {
    let r = rig();
    let id = r.ok("a1", "long");
    let queued = r.ok("a1", "next");
    r.jobs.tick();
    let mut r = r;
    let root = std::mem::take(&mut r.root);
    let fake = r.fake.clone();
    // The gateway goes away (its registry lock with it); the registry is reopened from disk.
    drop(r);
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let r = with_store(store, fake, root);
    r.jobs.reconcile();
    r.tick();
    assert_eq!(r.state("a1", &id), "running");
    assert_eq!(r.state("a1", &queued), "queued");
    assert_eq!(r.fake.w().starts.len(), 1, "never started again");
    assert!(r.fake.w().statuses >= 1, "polled instead");
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    assert_eq!(r.state("a1", &id), "succeeded");
    r.jobs.tick();
    assert_eq!(r.fake.w().starts.len(), 2);
}

#[test]
fn retention_keeps_the_newest_finished_jobs() {
    let r = rig();
    let mut ids = Vec::new();
    for i in 0..jobs::KEEP + 3 {
        let id = r.ok("a1", &format!("j{i}"));
        r.advance(10);
        r.jobs.tick();
        r.fake.set(&id, Probe::Exited(Some(0)));
        r.tick();
        assert_eq!(r.state("a1", &id), "succeeded");
        ids.push(id);
    }
    let kept = r.store.jobs(&agent("a1")).map(|v| v.len()).unwrap_or(0);
    assert_eq!(kept, jobs::KEEP);
    for old in &ids[..3] {
        assert_eq!(r.json(Route::Get(agent("a1"), job_id(old)), "").0, 404);
        assert!(!r.root.join("jobs/a1").join(old).exists());
    }
    assert!(r
        .root
        .join("jobs/a1")
        .join(&ids[3])
        .join("result.txt")
        .is_file());
}

#[test]
fn long_poll_returns_on_change_and_is_bounded() {
    let r = rig();
    let id = r.ok("a1", "a");
    assert_eq!(
        r.json(Route::Get(agent("a1"), job_id(&id)), "wait=31").0,
        400
    );
    assert_eq!(
        r.json(Route::Get(agent("a1"), job_id(&id)), "wait=x").0,
        400
    );
    let jobs = Arc::clone(&r.jobs);
    let t = Instant::now();
    let waiter = {
        let id = id.clone();
        std::thread::spawn(move || {
            match jobs.handle(Route::Get(agent("a1"), job_id(&id)), "wait=10") {
                Answer::Json(reply) => reply.body,
                Answer::Output(_) => String::new(),
            }
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    r.jobs.tick();
    let body = waiter.join().unwrap_or_default();
    assert_eq!(field(&body, "state"), "running");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    // Unchanged: returns after the wait with the same state.
    let t = Instant::now();
    let (_, body) = r.json(Route::Get(agent("a1"), job_id(&id)), "wait=1");
    assert_eq!(field(&body, "state"), "running");
    assert!(t.elapsed() >= Duration::from_secs(1));
    // Too many waiters at once.
    let handles: Vec<_> = (0..jobs::MAX_WAITERS)
        .map(|_| {
            let (jobs, id) = (Arc::clone(&r.jobs), id.clone());
            std::thread::spawn(move || {
                let _ = jobs.handle(Route::Get(agent("a1"), job_id(&id)), "wait=3");
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        r.json(Route::Get(agent("a1"), job_id(&id)), "wait=3").0,
        429
    );
    for h in handles {
        let _ = h.join();
    }
}

// ---- over HTTP -------------------------------------------------------------------------------

struct Rt;
impl Runtime for Rt {
    fn create(&self, _: &AgentId, _: &ac_ports::Boot) -> Result<(), PortError> {
        Ok(())
    }
    fn pause(&self, _: &AgentId) -> Result<(), PortError> {
        Ok(())
    }
    fn resume(&self, _: &AgentId, _: &ac_ports::Boot) -> Result<(), PortError> {
        Ok(())
    }
    fn destroy(&self, _: &AgentId, _: bool) -> Result<(), PortError> {
        Ok(())
    }
    fn running(&self) -> Result<Vec<AgentId>, PortError> {
        Ok(Vec::new())
    }
}

struct NoTerm;
impl ac_gateway::viewer::Terminal for NoTerm {
    fn prepare(&self, _: &AgentId) -> Result<(), String> {
        Err("none".into())
    }
    fn attach_view(&self, _: &AgentId) -> Result<ac_gateway::viewer::ViewClient, String> {
        Err("none".into())
    }
    fn attach_writer(&self, _: &AgentId) -> Result<ac_gateway::viewer::Writer, String> {
        Err("none".into())
    }
    fn scrollback(&self, _: &AgentId) -> Result<Vec<String>, String> {
        Err("none".into())
    }
    fn capture(&self, _: &AgentId, _: ac_viewer::windows::Target) -> Result<Vec<String>, String> {
        Err("none".into())
    }
    fn detach(&self, _: &AgentId, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn kill_clients(&self, _: &AgentId, _: bool) -> Result<(), String> {
        Ok(())
    }
}

fn admin_keys() -> Keys {
    let mut t = Tokens::default();
    let _ = t.add(Token::admin("owner", TOKEN));
    Keys::new(t)
}

fn serve(r: &Rig) -> SocketAddr {
    serve_with(r, admin_keys())
}

fn serve_with(r: &Rig, keys: Keys) -> SocketAddr {
    serve_app(r, keys, false)
}

/// Behind `tailscale serve` (ADR-024): failures are logged with the `Tailscale-User-Login`.
fn serve_behind_tailscale(r: &Rig) -> SocketAddr {
    serve_app(r, admin_keys(), true)
}

fn serve_app(r: &Rig, keys: Keys, tailscale: bool) -> SocketAddr {
    let fleet = Fleet::new(Rt, Arc::clone(&r.store));
    let api = Api::new(fleet).with_jobs(r.jobs.clone());
    let hub = Hub::new(NoTerm, r.root.join("history"));
    let app = App::new(api, hub, keys)
        .with_jobs(Arc::clone(&r.jobs))
        .with_tailscale_logins(tailscale);
    let server = Server::bind_shared("127.0.0.1:0".parse().unwrap_or_else(|e| panic!("{e}")), app)
        .unwrap_or_else(|e| panic!("bind: {e}"));
    let addr = server.local_addr().unwrap_or_else(|e| panic!("{e}"));
    std::thread::spawn(move || server.run());
    addr
}

/// (status, headers, body).
fn request(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String, String) {
    request_as(addr, TOKEN, method, path, body)
}

fn request_as(
    addr: SocketAddr,
    token: &str,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String, String) {
    let mut s = TcpStream::connect(addr).unwrap_or_else(|e| panic!("{e}"));
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\
         Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0);
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or_default();
    (status, head.to_lowercase(), body.to_owned())
}

#[test]
fn routes_over_http() {
    let r = rig();
    let addr = serve(&r);
    let base = "/api/v1/agents/a1/jobs";
    let (status, _, body) = request(addr, "POST", base, r#"{"prompt":"hi"}"#);
    assert_eq!(status, 202, "{body}");
    let id = field(&body, "job_id");
    for (method, path, want) in [
        ("GET", base.to_owned(), 200),
        ("GET", format!("{base}/{id}"), 200),
        ("GET", format!("{base}/{id}?wait=0"), 200),
        ("GET", format!("{base}/0000000000000000"), 404),
        ("GET", format!("{base}/..%2F..%2Fetc"), 400),
        ("GET", format!("{base}/A1"), 400),
        ("GET", format!("{base}/x;rm"), 400),
        ("GET", format!("{base}/{}", "a".repeat(33)), 400),
        ("GET", "/api/v1/agents/..%2Fa/jobs".to_owned(), 400),
        ("GET", "/api/v1/agents/BAD/jobs".to_owned(), 400),
        ("PUT", base.to_owned(), 405),
        ("DELETE", format!("{base}/{id}"), 405),
        ("GET", format!("{base}/{id}/cancel"), 405),
        ("POST", format!("{base}/{id}/output"), 405),
        ("GET", format!("{base}/{id}/explode"), 404),
        ("GET", "/api/v1/agents/zz/jobs".to_owned(), 404),
        ("POST", "/api/v1/agents/p1/jobs".to_owned(), 400),
    ] {
        let (status, _, body) = request(addr, method, &path, "");
        assert_eq!(status, want, "{method} {path}: {body}");
    }
    assert_eq!(
        request(addr, "POST", "/api/v1/agents/p1/jobs", r#"{"prompt":"x"}"#).0,
        409
    );
    // Without the token nothing is answered.
    let mut s = TcpStream::connect(addr).unwrap_or_else(|e| panic!("{e}"));
    let _ = write!(
        s,
        "GET {base} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    );
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    assert!(raw.starts_with("HTTP/1.1 401"), "{raw}");
    // A busy agent is not paused or destroyed unless forced, which interrupts its job.
    r.jobs.tick();
    assert_eq!(request(addr, "POST", "/api/v1/agents/a1/pause", "").0, 409);
    assert_eq!(request(addr, "DELETE", "/api/v1/agents/a1", "").0, 409);
    assert_eq!(
        request(addr, "POST", "/api/v1/agents/a1/pause?force=maybe", "").0,
        400
    );
    let (status, _, body) = request(addr, "POST", "/api/v1/agents/a1/pause?force=true", "");
    assert_eq!(
        (status, body.as_str()),
        (200, r#"{"id":"a1","state":"paused"}"#)
    );
    assert_eq!(r.state("a1", &id), "interrupted");
    assert_eq!(request(addr, "POST", "/api/v1/agents/a1/resume", "").0, 200);
    // Output is plain text that a browser will not sniff or render.
    let (status, head, body) = request(addr, "GET", &format!("{base}/{id}/output?part=stream"), "");
    assert_eq!(status, 200);
    assert_eq!(body, "", "an interrupted job was never collected");
    for h in [
        "content-type: text/plain; charset=utf-8",
        "x-content-type-options: nosniff",
        "content-security-policy: default-src 'none'; sandbox",
        "cache-control: no-store",
    ] {
        assert!(head.contains(h), "{h} missing: {head}");
    }
}

/// The launch contract (docs/launch-contract.md, #1066) end to end over HTTP, with one launcher
/// token as an operator would issue it: create an agent with only the `gateway` profile, submit a
/// job with a credential, wait for it, read its result and witness, then destroy and purge.
#[test]
fn the_launch_contract_end_to_end_over_http() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let r = rig();
    let dir = r.root.join("egress");
    let _ = std::fs::create_dir_all(dir.join("profiles"));
    let me = std::fs::metadata("/proc/self").map_or(0, |m| m.uid());
    for (name, text) in [
        (
            "profiles/gateway.txt",
            "!exclusive\nendpoint mcp.tail.test:8443\n",
        ),
        ("allow.txt", "api.anthropic.com\n"),
    ] {
        let _ = std::fs::write(dir.join(name), text);
        let _ = std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o600));
    }
    let egress = Arc::new(ac_gateway::egress::EgressStore::new(
        dir.join("agents"),
        dir.join("profiles"),
        dir.join("allow.txt"),
        "10.89.0.1:3128",
        me,
    ));
    let file = TokenFile::new(r.root.join("tokens"), me);
    let scopes = Scopes::parse("agents:read,agents:write,egress:write,jobs:read,jobs:write")
        .unwrap_or_else(|e| panic!("{e}"));
    let pool = Agents::parse("lel1,lel2").unwrap_or_else(|e| panic!("{e}"));
    let launcher = file
        .create("lel-launcher", scopes, pool, 1, None)
        .unwrap_or_else(|e| panic!("{e}"));
    let keys = Keys::new(Tokens::default());
    reload(&file, &keys);
    let fleet = Fleet::new(Rt, Arc::clone(&r.store)).with_egress(egress.clone());
    let api = Api::new(fleet)
        .with_jobs(r.jobs.clone())
        .with_egress(egress.clone());
    let app = App::new(api, Hub::new(NoTerm, r.root.join("history")), keys)
        .with_jobs(Arc::clone(&r.jobs));
    let server = Server::bind_shared("127.0.0.1:0".parse().unwrap_or_else(|e| panic!("{e}")), app)
        .unwrap_or_else(|e| panic!("bind: {e}"));
    let addr = server.local_addr().unwrap_or_else(|e| panic!("{e}"));
    std::thread::spawn(move || server.run());
    let call = |method: &str, path: &str, body: &str| {
        let (status, _, body) = request_as(addr, &launcher, method, path, body);
        (status, body)
    };

    // 1. Create the agent with only the gateway profile: it never has the base list.
    let (status, body) = call(
        "POST",
        "/api/v1/agents/lel1",
        r#"{"egress_profiles":["gateway"]}"#,
    );
    assert_eq!(status, 201, "{body}");
    let (_, body) = call("GET", "/api/v1/agents/lel1/egress", "");
    assert!(
        body.contains(r#""profiles":["gateway"]"#) && body.contains(r#""effective_hosts":1"#),
        "{body}"
    );
    assert_eq!(
        call("POST", "/api/v1/agents/a1", "").0,
        404,
        "outside the pool: not found to this token"
    );
    // 2. Submit the job with its credential and an idempotency key.
    let job = r#"{"prompt":"fix the test","timeout_secs":600,"idempotency_key":"claim-7","credential":"lel.claim-7.tok"}"#;
    let (status, body) = call("POST", "/api/v1/agents/lel1/jobs", job);
    assert_eq!(status, 202, "{body}");
    assert!(!body.contains("lel.claim-7.tok"), "{body}");
    let id = field(&body, "job_id");
    assert_eq!(
        field(&call("POST", "/api/v1/agents/lel1/jobs", job).1, "job_id"),
        id,
        "a retry is the same job"
    );
    // 3. It runs and ends; the launcher long-polls.
    r.jobs.tick();
    assert_eq!(
        r.fake.w().credentials.last().cloned(),
        Some((id.clone(), Some("lel.claim-7.tok".to_owned())))
    );
    let witness_path = format!("/api/v1/agents/lel1/jobs/{id}/witness");
    assert_eq!(call("GET", &witness_path, "").0, 409, "not before it ends");
    r.egress.set(Ok("ac-egress: allow 10.89.0.30 agent=lel1 mcp.tail.test:8443\n\
                     ac-egress: deny 10.89.0.30 agent=lel1 api.anthropic.com:443: not on allowlist\n"));
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    r.diff_all();
    let (status, body) = call("GET", &format!("/api/v1/agents/lel1/jobs/{id}?wait=30"), "");
    assert_eq!(
        (status, field(&body, "state").as_str()),
        (200, "succeeded"),
        "{body}"
    );
    // 4. The result is agent-written text.
    let (status, body) = call("GET", &format!("/api/v1/agents/lel1/jobs/{id}/output"), "");
    assert_eq!(status, 200);
    assert!(body.starts_with("result of"), "{body}");
    // 5. The witness, with a digest anyone can recompute from the record.
    let (status, body) = call("GET", &witness_path, "");
    assert_eq!(status, 200, "{body}");
    let parsed = rusty_json::Value::parse(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
    let text = |k: &str| {
        parsed
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let record = text("record");
    assert_eq!(text("sha256"), sha256_hex(record.as_bytes()));
    assert!(
        record.starts_with(&format!(
            "agent_cloud.witness v1\nagent lel1\njob {id}\nstate succeeded\n"
        )),
        "{record}"
    );
    assert!(record.ends_with("egress journal 2\negress_allow mcp.tail.test:8443 1\negress_deny api.anthropic.com:443 1\n"), "{record}");
    // 6. Destroy and purge: the agent, its workspace and its jobs go.
    let (status, body) = call("DELETE", "/api/v1/agents/lel1?purge=true", "");
    assert_eq!(status, 200, "{body}");
    let (status, body) = call("GET", "/api/v1/agents/lel1", "");
    assert_eq!(status, 200);
    assert!(body.contains(r#""state":"destroyed""#), "{body}");
    assert_eq!(
        call("GET", "/api/v1/agents/lel1/jobs", "").1,
        r#"{"jobs":[]}"#
    );
    let agents = std::fs::read_to_string(dir.join("agents")).unwrap_or_default();
    assert!(
        !agents.contains("lel1"),
        "credential and attachment forgotten: {agents}"
    );
}

/// Tokens made as `ac-gateway token create` makes them, plus an admin one.
struct Scoped {
    file: TokenFile,
    keys: Keys,
    jobs_a1: String,
    viewer: String,
    read_a1: String,
}

fn scoped(root: &Path) -> Scoped {
    use std::os::unix::fs::MetadataExt;
    let _ = std::fs::create_dir_all(root);
    let me = std::fs::metadata("/proc/self").map_or(0, |m| m.uid());
    let file = TokenFile::new(root.join("tokens"), me);
    let make = |name: &str, scopes: &str, agents: &str| {
        let scopes = Scopes::parse(scopes).unwrap_or_else(|e| panic!("{e}"));
        let agents = Agents::parse(agents).unwrap_or_else(|e| panic!("{e}"));
        file.create(name, scopes, agents, 1, None)
            .unwrap_or_else(|e| panic!("{e}"))
    };
    let jobs_a1 = make("jobs-a1", "jobs:read,jobs:write", "a1");
    let viewer = make("watch", "viewer:read", "*");
    let read_a1 = make("read-a1", "agents:read", "a1");
    let keys = Keys::new(Tokens::default());
    reload(&file, &keys);
    Scoped {
        file,
        keys,
        jobs_a1,
        viewer,
        read_a1,
    }
}

/// What the gateway's watcher does when the file changes.
fn reload(file: &TokenFile, keys: &Keys) {
    let mut t = file.list().unwrap_or_else(|e| panic!("{e}"));
    let _ = t.add(Token::admin("owner", TOKEN));
    keys.set(t);
}

#[test]
fn scoped_tokens_over_http() {
    let r = rig();
    let t = scoped(&r.root);
    let addr = serve_with(&r, t.keys.clone());
    let status =
        |token: &str, method: &str, path: &str| request_as(addr, token, method, path, "").0;
    let base = "/api/v1/agents/a1";
    let term = format!("{base}/term/0011223344556677");

    // A jobs token for a1: its jobs, nothing else.
    let (code, _, body) = request_as(
        addr,
        &t.jobs_a1,
        "POST",
        &format!("{base}/jobs"),
        r#"{"prompt":"hi"}"#,
    );
    assert_eq!(code, 202, "{body}");
    let job = field(&body, "job_id");
    assert_eq!(
        status(&t.jobs_a1, "GET", &format!("{base}/jobs/{job}")),
        200
    );
    assert_eq!(status(&t.jobs_a1, "GET", &format!("{base}/jobs")), 200);
    for (method, path) in [
        ("POST", format!("{base}/pause")),
        ("POST", format!("{base}/pause?force=true")),
        ("POST", format!("{base}/resume")),
        ("POST", base.to_owned()),
        ("DELETE", base.to_owned()),
        ("DELETE", format!("{base}?purge=true&force=true")),
        ("GET", base.to_owned()),
        ("GET", "/api/v1/agents".to_owned()),
        ("GET", format!("{base}/term")),
        ("GET", format!("{base}/history")),
        ("POST", format!("{term}/takeover")),
        ("POST", format!("{term}/takeover?force=true")),
        ("POST", format!("{term}/keys")),
    ] {
        assert_eq!(
            status(&t.jobs_a1, method, &path),
            403,
            "jobs token: {method} {path}"
        );
    }
    // Other agents do not exist for it, whether they exist or not. (A wrong method is still 405:
    // that depends on the path's shape alone.)
    for (method, path) in [
        ("GET", "/api/v1/agents/a2/jobs"),
        ("POST", "/api/v1/agents/a2/jobs"),
        ("POST", "/api/v1/agents/a2/pause"),
        ("GET", "/api/v1/agents/a2"),
        ("DELETE", "/api/v1/agents/a2"),
        ("GET", "/api/v1/agents/zz/jobs"),
        ("GET", "/api/v1/agents/..%2Fa1/jobs"),
        ("GET", "/api/v1/agents/a2/term"),
    ] {
        assert_eq!(status(&t.jobs_a1, method, path), 404, "{method} {path}");
    }
    let (code, _, body) = request_as(addr, &t.jobs_a1, "GET", "/api/v1/whoami", "");
    assert_eq!(
        (code, body.as_str()),
        (
            200,
            r#"{"name":"jobs-a1","scopes":["jobs:read","jobs:write"],"agents":["a1"],"expires":null}"#
        )
    );
    assert!(!body.contains(&t.jobs_a1));

    // A viewer:read token watches and reads history, never types or takes over.
    assert_eq!(status(&t.viewer, "GET", &format!("{base}/history")), 200);
    for action in [
        "takeover",
        "takeover?force=true",
        "release",
        "keys",
        "text",
        "paste",
        "resize?cols=80&rows=24",
    ] {
        assert_eq!(
            status(&t.viewer, "POST", &format!("{term}/{action}")),
            403,
            "{action}"
        );
    }
    assert_eq!(status(&t.viewer, "POST", &format!("{base}/jobs")), 403);
    let (_, _, body) = request_as(addr, &t.viewer, "GET", "/api/v1/whoami", "");
    assert_eq!(
        body,
        r#"{"name":"watch","scopes":["viewer:read"],"agents":"*","expires":null}"#
    );

    // The list shows a restricted token only its agents.
    let (code, _, body) = request_as(addr, &t.read_a1, "GET", "/api/v1/agents", "");
    assert_eq!(
        (code, body.as_str()),
        (200, r#"{"agents":[{"id":"a1","state":"running"}]}"#)
    );
    assert_eq!(status(&t.read_a1, "GET", "/api/v1/agents/a2"), 404);

    // The admin token still does everything; audit lines name the token, never the secret.
    assert_eq!(status(TOKEN, "POST", "/api/v1/agents/a2/pause"), 200);
    let (_, _, history) = request(addr, "GET", &format!("{base}/history"), "");
    assert!(
        history.contains(&format!(
            "audit token=jobs-a1 action=job-submit job={job} status=202"
        )),
        "{history}"
    );
    let (_, _, history) = request(addr, "GET", "/api/v1/agents/a2/history", "");
    assert!(
        history.contains("audit token=owner action=pause status=200"),
        "{history}"
    );
    assert!(!history.contains(TOKEN) && !history.contains(&t.jobs_a1));
    let refused = request_as(addr, &t.jobs_a1, "GET", &format!("{base}/history"), "");
    assert_eq!(
        refused.0, 403,
        "denied calls are not audited in the agent's history"
    );

    // Revoked and reloaded: the token stops working; the others do not.
    assert!(t.file.revoke("jobs-a1").is_ok());
    reload(&t.file, &t.keys);
    assert_eq!(status(&t.jobs_a1, "GET", &format!("{base}/jobs")), 401);
    assert_eq!(status(&t.viewer, "GET", &format!("{base}/history")), 200);
}

#[test]
fn expired_tokens_are_refused_and_live_ones_say_when() {
    let r = rig();
    let t = scoped(&r.root);
    let read = Scopes::parse("agents:read").unwrap_or_else(|e| panic!("{e}"));
    let now = tokens::unix_now();
    let make = |name: &str, created: u64| {
        t.file
            .create(name, read, Agents::All, created, Some(3_600))
            .unwrap_or_else(|e| panic!("{e}"))
    };
    let live = make("live", now);
    let old = make("old", now - 7_200);
    reload(&t.file, &t.keys);
    let addr = serve_with(&r, t.keys.clone());

    let (code, _, body) = request_as(addr, &live, "GET", "/api/v1/whoami", "");
    assert_eq!(code, 200, "{body}");
    assert!(
        body.ends_with(&format!(r#""expires":{}}}"#, now + 3_600)),
        "{body}"
    );
    assert_eq!(request_as(addr, &live, "GET", "/api/v1/agents", "").0, 200);
    for path in ["/api/v1/agents", "/api/v1/whoami", "/api/v1/agents/a1"] {
        assert_eq!(request_as(addr, &old, "GET", path, "").0, 401, "{path}");
    }
    // Still in the file, so `token list` shows it, until revoked.
    assert!(t
        .file
        .list()
        .is_ok_and(|l| l.iter().any(|k| k.name == "old")));
}

/// A guess as tailnet user `login` (no login: a caller on the host itself, or a tagged device).
fn guess_as(addr: SocketAddr, login: Option<&str>, i: usize) -> u16 {
    let mut s = TcpStream::connect(addr).unwrap_or_else(|e| panic!("{e}"));
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let header = login.map_or(String::new(), |l| format!("Tailscale-User-Login: {l}\r\n"));
    let _ = write!(
        s,
        "GET /api/v1/agents HTTP/1.1\r\nHost: {addr}\r\n{header}Authorization: Bearer guess{i}\r\n\
         Connection: close\r\n\r\n"
    );
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    raw.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0)
}

/// Card #470 review: behind `tailscale serve` the failure count stays one for the gateway. A
/// process on the host reaches loopback without Serve and can name a new tailnet user on every
/// guess; per-login counts logged all 2000 of 2000 such guesses. Red at a0e6b71.
#[test]
fn failed_auth_stays_limited_behind_tailscale_serve_whatever_login_is_sent() {
    let r = rig();
    let addr = serve_behind_tailscale(&r);
    let codes: Vec<u16> = (0..25)
        .map(|i| guess_as(addr, Some(&format!("user{i}@example.com")), i))
        .collect();
    assert_eq!(codes[..19], [401; 19]);
    assert!(codes[19..].iter().all(|c| *c == 429), "{codes:?}");
    assert_eq!(
        guess_as(addr, None, 0),
        429,
        "a caller with no login shares it"
    );
    assert_eq!(
        request(addr, "GET", "/api/v1/agents", "").0,
        200,
        "a valid token still works"
    );
}

#[test]
fn failed_auth_is_limited_without_locking_out_valid_tokens() {
    let r = rig();
    let addr = serve(&r);
    let codes: Vec<u16> = (0..25)
        .map(|i| request_as(addr, &format!("guess{i}"), "GET", "/api/v1/agents", "").0)
        .collect();
    assert_eq!(codes[..19], [401; 19]);
    assert!(codes[19..].iter().all(|c| *c == 429), "{codes:?}");
    assert_eq!(request(addr, "GET", "/api/v1/agents", "").0, 200);
    for hostile in [
        "Bearer",
        "Basic czNjcmV0",
        "Bearer s3cret\u{0}",
        "Bearer s3cret s3cret",
    ] {
        let mut s = TcpStream::connect(addr).unwrap_or_else(|e| panic!("{e}"));
        let _ = write!(
            s,
            "GET /api/v1/agents HTTP/1.1\r\nHost: {addr}\r\nAuthorization: {hostile}\r\nConnection: close\r\n\r\n"
        );
        let mut raw = String::new();
        let _ = s.read_to_string(&mut raw);
        let code: u16 = raw.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0);
        assert!(code == 429 || code == 400, "{hostile:?}: {raw}");
    }
}

// ---- the ctr runner, against a mock spawner ---------------------------------------------------

fn ctr(
    root: &Path,
    stdout: &str,
) -> (
    CtrRuntime<MockSpawner>,
    Arc<Mutex<Vec<platform_mock::process::SpawnRecord>>>,
) {
    let spawner = MockSpawner::new().script_with_output("timeout", ExitStatus::Code(0), stdout);
    let log = Arc::clone(&spawner.spawned);
    let cfg = CtrConfig {
        ctr_bin: "ctr".into(),
        namespace: "agents".into(),
        image: "agent:latest".into(),
        workspace_root: root.join("workspaces"),
        checkpoint_root: root.join("checkpoints"),
        backup_root: root.join("backups"),
        btrfs_bin: "btrfs".into(),
        env_dir: root.join("boot"),
        workspace_owner: None,
        network: None,
        vc_root: root.join("vc"),
        task_root: root.join("task"),
        command_timeout: None,
        trace: false,
        limits: Default::default(),
        default_guest_mib: None,
        cgroup_root: "/sys/fs/cgroup".into(),
    };
    let _ = std::fs::create_dir_all(root.join("workspaces/a1"));
    (CtrRuntime::new(spawner, cfg), log)
}

fn argvs(log: &Mutex<Vec<platform_mock::process::SpawnRecord>>) -> Vec<Vec<String>> {
    let log = log.lock().unwrap_or_else(|e| e.into_inner());
    log.iter()
        .map(|r| {
            std::iter::once(&r.program)
                .chain(&r.argv)
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        })
        .collect()
}

/// JSON string literal for `s`.
fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Prompts built from every hostile fragment, in many orders and repeats (xorshift, fixed seed).
fn hostile_prompts() -> Vec<String> {
    const BITS: [&str; 16] = [
        "\n",
        "\r\n",
        "'",
        "\"",
        "$(touch /tmp/pwned)",
        "`id`",
        "\0",
        ";",
        "; rm -rf / #",
        "\\",
        "${HOME}",
        "|| true",
        "&&",
        "$1",
        "--dangerously-skip-permissions",
        "é漢",
    ];
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut out: Vec<String> = BITS.iter().map(|b| format!("P{b}Q")).collect();
    out.push(BITS.concat());
    for n in 0..200 {
        let mut p = format!("MARK{n}:");
        for _ in 0..12 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            p.push_str(BITS[(x % BITS.len() as u64) as usize]);
        }
        out.push(p);
    }
    out
}

#[test]
fn ctr_start_is_argv_only_and_the_prompt_arrives_byte_for_byte() {
    let root = tmp();
    let (rt, log) = ctr(&root, "");
    let flags: Vec<String> = FLAGS.map(str::to_owned).to_vec();
    let model = model_url();
    for (n, prompt) in hostile_prompts().iter().enumerate() {
        let job = JobId::from_random([n as u8, 1, 2, 3, 4, 5, 6, 7]);
        // Without a credential the model URL is not passed on.
        let r = rt.start(
            &agent("a1"),
            &job,
            prompt.as_bytes(),
            None,
            Some(&model),
            60,
            &flags,
        );
        assert!(r.is_ok(), "{r:?}");
        let file = root.join(format!("workspaces/a1/.job-{job}.prompt"));
        assert_eq!(
            std::fs::read(&file).ok().as_deref(),
            Some(prompt.as_bytes())
        );
        let argv = argvs(&log).pop().unwrap_or_default();
        // timeout -s TERM -k 3 30 ctr -n agents task exec --exec-id <x> a1 sh -c <START>
        // ac-job-start <RUN> <job> <0|1> <model|-> <secs> <flags...>: constants, the job id,
        // whether a credential follows on stdin, the operator's model URL, and their flags only.
        assert_eq!(argv[..6], ["timeout", "-s", "TERM", "-k", "3", "30"]);
        assert_eq!(argv[6..11], ["ctr", "-n", "agents", "task", "exec"]);
        assert_eq!(argv[13..16], ["a1", "sh", "-c"]);
        assert_eq!(argv[17], "ac-job-start");
        assert_eq!(
            argv[19..23],
            [
                job.to_string(),
                "0".to_owned(),
                "-".to_owned(),
                "360".to_owned()
            ]
        );
        assert_eq!(argv[23..], flags[..]);
        let held = log.lock().map(|l| {
            l.iter()
                .all(|r| matches!(r.stdin, platform_mock::process::StdioKind::Pipe))
        });
        assert_eq!(held.ok(), Some(true), "every exec's stdin is held open");
        for a in &argv {
            assert!(!a.contains(prompt.as_str()), "prompt in argv");
            assert!(
                !a.contains("MARK") && !a.contains("pwned"),
                "prompt fragment in {a:?}"
            );
        }
    }
    // An existing name, a symlink included, is never followed or overwritten.
    let job = JobId::from_random([9; 8]);
    let victim = root.join("victim");
    let _ = std::fs::write(&victim, "keep");
    let link = root.join(format!("workspaces/a1/.job-{job}.prompt"));
    let _ = std::os::unix::fs::symlink(&victim, &link);
    assert!(rt
        .start(&agent("a1"), &job, b"evil", None, None, 60, &flags)
        .is_err());
    assert_eq!(
        std::fs::read_to_string(&victim).ok().as_deref(),
        Some("keep")
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn ctr_start_hands_a_credential_on_stdin_never_in_argv_or_the_workspace() {
    let root = tmp();
    let (rt, log) = ctr(&root, "");
    let flags: Vec<String> = FLAGS.map(str::to_owned).to_vec();
    let job = JobId::from_random([7; 8]);
    let cred = Credential::parse("LEL-SECRET-token.42").unwrap_or_else(|e| panic!("{e}"));
    let r = rt.start(&agent("a1"), &job, b"go", Some(&cred), None, 60, &flags);
    assert!(r.is_ok(), "{r:?}");
    let argv = argvs(&log).pop().unwrap_or_default();
    assert_eq!(
        argv[19..23],
        [
            job.to_string(),
            "1".to_owned(),
            "-".to_owned(),
            "360".to_owned()
        ]
    );
    assert!(
        argv.iter().all(|a| !a.contains("LEL-SECRET")),
        "credential in argv"
    );
    // The start script reads one line into the guest's tmpfs and the runner removes it.
    assert!(argv[16].contains("IFS= read -r secret") && argv[16].contains("/dev/shm/ac-job-"));
    assert!(argv[18].contains("rm -rf -- \"$c\""), "runner cleanup");
    let leaked = walk(&root.join("workspaces"))
        .into_iter()
        .any(|p| std::fs::read(&p).is_ok_and(|b| b.windows(10).any(|w| w == b"LEL-SECRET")));
    assert!(!leaked, "credential written under the workspace root");
    // With a model URL, it goes to the runner, which exports it with the credential as token.
    let job = JobId::from_random([8; 8]);
    let r = rt.start(
        &agent("a1"),
        &job,
        b"go",
        Some(&cred),
        Some(&model_url()),
        60,
        &flags,
    );
    assert!(r.is_ok(), "{r:?}");
    let argv = argvs(&log).pop().unwrap_or_default();
    assert_eq!(argv[21], "https://gw.tail.test:8443/v1");
    assert!(argv[18].contains("ANTHROPIC_BASE_URL=\"$model\""));
    assert!(argv[18].contains("ANTHROPIC_AUTH_TOKEN=$(cat \"$c/credential\")"));
    assert!(argv.iter().all(|a| !a.contains("LEL-SECRET")));
    let _ = std::fs::remove_dir_all(root);
}

fn model_url() -> ModelUrl {
    ModelUrl::parse("https://gw.tail.test:8443/v1").unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn the_model_url_goes_to_the_runner_with_every_start() {
    let (store, root) = registry();
    let r = build_with(store, Fake::default(), root, None, |j| {
        j.with_model_url(model_url())
    });
    let id = field(
        &r.submit("a1", &format!(r#"{{"prompt":"go","credential":"{CRED}"}}"#))
            .1,
        "job_id",
    );
    r.jobs.tick();
    assert_eq!(
        r.fake.w().models.last().cloned(),
        Some((id, Some("https://gw.tail.test:8443/v1".to_owned())))
    );
}

/// Every file under `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        match p.is_dir() {
            true => out.extend(walk(&p)),
            false => out.push(p),
        }
    }
    out
}

#[test]
fn hostile_prompt_through_the_api_reaches_the_file_intact() {
    let root = tmp();
    // Every exec "prints" this: start ignores it, and it lets cancel kill the job.
    let (rt, log) = ctr(&root, "killed\n");
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let _ = store.set_state(&agent("a1"), State::Running);
    let jobs = jobs_over(&store, rt, &root);
    for prompt in hostile_prompts().iter().take(40) {
        let body = format!(r#"{{"prompt":{}}}"#, json_string(prompt));
        let reply = jobs.submit(&agent("a1"), Some(State::Running), body.as_bytes());
        assert_eq!(reply.status, 202, "{}", reply.body);
        let id = field(&reply.body, "job_id");
        jobs.tick();
        let file = root.join(format!("workspaces/a1/.job-{id}.prompt"));
        assert_eq!(
            std::fs::read(&file).ok().as_deref(),
            Some(prompt.as_bytes())
        );
        assert!(argvs(&log).iter().flatten().all(|a| !a.contains("MARK")));
        // End it so the next one starts.
        let _ = jobs.handle(Route::Cancel(agent("a1"), job_id(&id)), "");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn ctr_status_kill_and_read_parse_strictly() {
    let root = tmp();
    let job = JobId::from_random([1; 8]);
    let a1 = agent("a1");
    for (out, want) in [
        ("running\n", Ok(Probe::Running)),
        ("exit 0\n", Ok(Probe::Exited(Some(0)))),
        ("exit 137\n", Ok(Probe::Exited(Some(137)))),
        ("exit \n", Ok(Probe::Exited(None))),
        ("gone\n", Ok(Probe::Gone)),
        ("pwned\n", Err(())),
    ] {
        let (rt, log) = ctr(&root, out);
        assert_eq!(rt.status(&a1, &job).map_err(drop), want, "{out:?}");
        let argv = argvs(&log).pop().unwrap_or_default();
        assert_eq!(
            argv[..6],
            ["timeout", "-s", "TERM", "-k", "3", "10"],
            "a 10 s probe"
        );
        assert_eq!(argv.last(), Some(&job.to_string()));
    }
    for (out, ok) in [("killed\n", true), ("gone\n", true), ("alive: 12\n", false)] {
        let (rt, _) = ctr(&root, out);
        assert_eq!(rt.kill(&a1, &job).is_ok(), ok, "{out:?}");
    }
    let (rt, log) = ctr(&root, "x");
    let _ = rt.read(&a1, &job, Part::Result);
    let _ = rt.read(&a1, &job, Part::Stream);
    let all = argvs(&log);
    let tails: Vec<&[String]> = all.iter().map(|a| &a[14..]).collect();
    assert_eq!(
        tails[0],
        [
            "head",
            "-c",
            "262144",
            "--",
            &format!("/workspace/.jobs/{job}/result.txt")
        ]
    );
    assert_eq!(
        tails[1],
        [
            "tail",
            "-c",
            "1048576",
            "--",
            &format!("/workspace/.jobs/{job}/stream.jsonl")
        ]
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn permission_flags() {
    let tools: Vec<String> = jobs::DEFAULT_TOOLS.split(',').map(str::to_owned).collect();
    let flags = jobs::claude_flags(None, None, false).unwrap_or_default();
    assert_eq!(
        flags[..3],
        ["--permission-mode", "acceptEdits", "--allowedTools"]
    );
    assert_eq!(flags[3..], tools[..]);
    assert!(flags.iter().all(|f| f != "--dangerously-skip-permissions"));
    assert_eq!(
        jobs::claude_flags(Some("plan"), Some(" Read , Bash(git log:*) ,"), false).ok(),
        Some(
            [
                "--permission-mode",
                "plan",
                "--allowedTools",
                "Read",
                "Bash(git log:*)"
            ]
            .map(str::to_owned)
            .to_vec()
        )
    );
    assert!(jobs::claude_flags(Some("bypassPermissions"), None, false).is_err());
    assert!(jobs::claude_flags(Some("yolo"), None, false).is_err());
    assert!(jobs::claude_flags(None, Some("Read,--dangerously-skip-permissions"), false).is_err());
    assert!(jobs::claude_flags(None, Some("Read\nWrite"), false).is_err());
    assert_eq!(
        jobs::claude_flags(Some("plan"), None, true).ok(),
        Some(vec!["--dangerously-skip-permissions".to_owned()])
    );
}

#[test]
fn running_job_is_probed_rarely_until_it_says_it_finished() {
    let r = rig();
    let id = r.ok("a1", "long");
    r.jobs.tick();
    r.jobs.tick();
    let first = r.fake.w().statuses;
    assert_eq!(first, 1, "probed once on the tick after it started");
    for _ in 0..29 {
        r.advance(1_000);
        r.jobs.tick();
    }
    assert_eq!(r.fake.w().statuses, first, "no exec for 29 s");
    r.advance(1_000);
    r.jobs.tick();
    assert_eq!(r.fake.w().statuses, first + 1, "then one per 30 s");
    // The marker brings the next probe forward, after at least 3 s.
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.advance(1_000);
    r.jobs.tick();
    assert_eq!(r.state("a1", &id), "running");
    r.advance(2_000);
    r.jobs.tick();
    assert_eq!(r.state("a1", &id), "succeeded");
}

// ---- the start gate (ADR-013) -----------------------------------------------------------------

#[test]
fn queued_reason_follows_the_gate_and_fifo_holds_across_agents() {
    let (r, load) = gated(Limits {
        max_running: 1,
        ..Limits::for_cores(4)
    });
    load.set(Some(HOT));
    let first = r.ok("a1", "one");
    r.advance(1);
    let behind = r.ok("a1", "two");
    r.advance(1);
    let other = r.ok("a2", "three");
    assert_eq!(r.reason("a1", &first), "null", "not looked at yet");
    r.jobs.tick();
    assert!(r.started().is_empty(), "host busy: nothing starts");
    assert_eq!(r.reason("a1", &first), "host busy");
    assert_eq!(r.reason("a1", &behind), "agent busy");
    assert_eq!(r.reason("a2", &other), "host busy");
    load.set(Some(IDLE));
    r.jobs.tick();
    assert_eq!(r.started(), std::slice::from_ref(&first), "the oldest");
    assert_eq!(r.reason("a1", &first), "null", "running");
    assert_eq!(r.reason("a2", &other), "job slots full");
    let counts = r
        .jobs
        .counts()
        .map(|c| (c.running, c.queued, c.max_running));
    assert_eq!(counts, Some((1, 2, 1)));
    r.fake.set(&first, Probe::Exited(Some(0)));
    r.tick();
    assert_eq!(r.state("a1", &first), "succeeded");
    assert_eq!(r.started().len(), 1, "its slot frees at the next tick");
    r.tick();
    // a1's second job is older than a2's: it goes first although a1 just ran one.
    assert_eq!(r.started(), [first, behind.clone()]);
    assert_eq!(r.reason("a2", &other), "job slots full");
}

#[test]
fn starts_are_spaced_host_wide() {
    let (r, _load) = gated(Limits::for_cores(4));
    let a = r.ok("a1", "one");
    r.advance(1);
    let b = r.ok("a2", "two");
    r.jobs.tick();
    assert_eq!(r.started(), std::slice::from_ref(&a));
    assert_eq!(r.reason("a2", &b), "start spacing");
    r.advance(14_999);
    r.jobs.tick();
    assert_eq!(r.started().len(), 1);
    r.advance(1);
    r.jobs.tick();
    assert_eq!(r.started(), [a.clone(), b.clone()]);
    let gap = |j: &str, id: &str| {
        field(&r.get(j, id), "started_ms")
            .parse::<u64>()
            .unwrap_or(0)
    };
    assert_eq!(gap("a2", &b) - gap("a1", &a), 15_000);
}

#[test]
fn queue_wait_does_not_count_against_the_timeout() {
    let (r, _load) = gated(Limits {
        max_running: 1,
        ..Limits::for_cores(4)
    });
    let long = r.ok("a1", "long");
    r.jobs.tick();
    let (status, body) = r.submit("a2", r#"{"prompt":"short","timeout_secs":60}"#);
    assert_eq!(status, 202);
    let short = field(&body, "job_id");
    // Ten minutes in the queue, ten times its timeout.
    for _ in 0..120 {
        r.tick();
    }
    assert_eq!(r.state("a2", &short), "queued");
    assert_eq!(r.reason("a2", &short), "job slots full");
    r.fake.set(&long, Probe::Exited(Some(0)));
    r.tick();
    r.tick();
    assert_eq!(r.state("a2", &short), "running");
    r.advance(55_000);
    r.jobs.tick();
    assert_eq!(
        r.state("a2", &short),
        "running",
        "its 60 s run from its start"
    );
    r.advance(5_000);
    r.jobs.tick();
    assert_eq!(r.state("a2", &short), "timed_out");
}

#[test]
fn a_job_cancelled_while_queued_never_starts() {
    let (r, load) = gated(Limits::for_cores(4));
    load.set(Some(HOT));
    let id = r.ok("a1", "never");
    r.jobs.tick();
    let (status, body) = r.json(Route::Cancel(agent("a1"), job_id(&id)), "");
    assert_eq!((status, field(&body, "state")), (200, "cancelled".into()));
    assert_eq!(field(&body, "queued_reason"), "null");
    load.set(Some(IDLE));
    r.tick();
    r.tick();
    assert!(r.started().is_empty());
    assert_eq!(r.jobs.counts().map(|c| (c.running, c.queued)), Some((0, 0)));
}

#[test]
fn unreadable_pressure_skips_only_the_pressure_gate() {
    let (r, load) = gated(Limits {
        max_running: 1,
        ..Limits::for_cores(4)
    });
    load.set(None);
    let a = r.ok("a1", "one");
    r.advance(1);
    let b = r.ok("a2", "two");
    r.jobs.tick();
    assert_eq!(r.started(), [a]);
    assert_eq!(r.reason("a2", &b), "job slots full");
}

/// A restarted gateway finds the running job in the registry: it is polled, not started again,
/// and it fills its slot.
#[test]
fn restart_counts_re_attached_jobs_against_the_cap() {
    let one = Limits {
        max_running: 1,
        ..Limits::for_cores(4)
    };
    let (r, load) = gated(one);
    let id = r.ok("a1", "long");
    r.jobs.tick();
    let mut r = r;
    let root = std::mem::take(&mut r.root);
    let fake = r.fake.clone();
    drop(r);
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let r = build(store, fake, root, Some((one, load)));
    r.jobs.reconcile();
    let waiting = r.ok("a2", "next");
    r.tick();
    assert_eq!(r.state("a1", &id), "running");
    assert_eq!(r.reason("a2", &waiting), "job slots full");
    assert_eq!(
        r.started(),
        std::slice::from_ref(&id),
        "never started again"
    );
    assert_eq!(r.jobs.counts().map(|c| c.running), Some(1));
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    r.tick();
    assert_eq!(r.started(), [id, waiting]);
}

/// Through the real `ctr` runner (mock spawner): no start exec while the gate is shut, one as soon
/// as it opens.
#[test]
fn queued_job_starts_through_ctr_when_the_gate_opens_and_not_before() {
    let root = tmp();
    let (rt, log) = ctr(&root, "");
    let store = Arc::new(EngineStore::open(&root.join("data")).unwrap_or_else(|e| panic!("{e}")));
    let _ = store.set_state(&agent("a1"), State::Running);
    let load = Load::default();
    load.set(Some(HOT));
    let jobs = jobs_over(&store, rt, &root).with_gate(Limits::for_cores(4), load.clone());
    let r = jobs.submit(&agent("a1"), Some(State::Running), br#"{"prompt":"hi"}"#);
    assert_eq!(r.status, 202);
    let id = field(&r.body, "job_id");
    let starts = || {
        argvs(&log)
            .iter()
            .filter(|a| a.iter().any(|x| x == "ac-job-start") && a.contains(&id))
            .count()
    };
    for _ in 0..3 {
        jobs.tick();
    }
    assert_eq!(
        starts(),
        0,
        "nothing reaches the agent while the host is busy"
    );
    let get = |q| match jobs.handle(Route::Get(agent("a1"), job_id(&id)), q) {
        Answer::Json(r) => r.body,
        Answer::Output(_) => String::new(),
    };
    assert_eq!(field(&get(""), "queued_reason"), "host busy");
    load.set(Some(IDLE));
    jobs.tick();
    assert_eq!(starts(), 1);
    assert_eq!(field(&get(""), "state"), "running");
    let _ = std::fs::remove_dir_all(root);
}

// ---- the AG-UI event stream (#471) -----------------------------------------------------------

const LOG: &str = concat!(
    r#"{"type":"system","subtype":"init"}"#,
    "\n",
    r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Looking."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
    "\n",
    r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"src"}]}}"#,
    "\n",
    "not json\n",
    r#"{"type":"result","result":"done"}"#,
    "\n",
);

/// A rig whose event streams poll every 20 ms.
fn quick() -> Rig {
    let (store, root) = registry();
    build_with(store, Fake::default(), root, None, |j| {
        j.with_events_poll(Duration::from_millis(20))
    })
}

/// (type, SSE id) of each event in an SSE body read raw (chunk-size lines are skipped).
fn events_of(body: &str) -> Vec<(String, Option<u64>)> {
    let mut out = Vec::new();
    let mut id = None;
    for line in body.lines() {
        if let Some(n) = line.strip_prefix("id: ") {
            id = n.trim().parse().ok();
        } else if let Some(data) = line.strip_prefix("data: ") {
            out.push((field(data, "type"), id.take()));
        }
    }
    out
}

fn types(events: &[(String, Option<u64>)]) -> Vec<&str> {
    events.iter().map(|(t, _)| t.as_str()).collect()
}

/// Run `id` to `probe` with `log` written.
fn finish(r: &Rig, id: &str, log: &str, probe: Probe) {
    r.jobs.tick();
    r.fake
        .w()
        .logs
        .insert(id.to_owned(), log.as_bytes().to_vec());
    r.fake.set(id, probe);
    r.tick();
}

#[test]
fn an_ended_job_replays_as_one_ag_ui_run_in_order() {
    let r = quick();
    let addr = serve(&r);
    let id = r.ok("a1", "go");
    finish(&r, &id, LOG, Probe::Exited(Some(0)));
    assert_eq!(r.state("a1", &id), "succeeded");
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let (status, head, body) = request(addr, "GET", &path, "");
    assert_eq!(status, 200, "{body}");
    for h in [
        "content-type: text/event-stream",
        "x-content-type-options: nosniff",
    ] {
        assert!(head.contains(h), "{h}: {head}");
    }
    let events = events_of(&body);
    assert_eq!(
        types(&events),
        [
            "RUN_STARTED",
            "STATE_SNAPSHOT",
            "TEXT_MESSAGE_START",
            "TEXT_MESSAGE_CONTENT",
            "TEXT_MESSAGE_END",
            "TOOL_CALL_START",
            "TOOL_CALL_ARGS",
            "TOOL_CALL_END",
            "TOOL_CALL_RESULT",
            "RUN_FINISHED",
        ],
        "{body}"
    );
    // A line's events carry its line number once, on the last of them.
    let ids: Vec<u64> = events.iter().filter_map(|e| e.1).collect();
    assert_eq!(ids, [2, 3], "{body}");
    assert!(
        body.contains(r#""runId":""#) && body.contains(&id),
        "{body}"
    );
    assert!(body.contains(r#""delta":"Looking.""#), "{body}");
    assert!(
        !body.contains("log_incomplete"),
        "a whole copy is complete: {body}"
    );

    // Resuming after line 2 sends only what follows it.
    let (_, _, again) = request(addr, "GET", &format!("{path}?after=2"), "");
    assert_eq!(
        types(&events_of(&again)),
        [
            "RUN_STARTED",
            "STATE_SNAPSHOT",
            "TOOL_CALL_RESULT",
            "RUN_FINISHED"
        ],
        "{again}"
    );
    assert_eq!(request(addr, "GET", &format!("{path}?after=x"), "").0, 400);
    assert_eq!(
        request(
            addr,
            "GET",
            "/api/v1/agents/a1/jobs/0000000000000000/events",
            ""
        )
        .0,
        404
    );
    assert_eq!(request(addr, "POST", &path, "").0, 405);
}

#[test]
fn failed_and_cancelled_jobs_end_with_run_error() {
    let r = quick();
    let addr = serve(&r);
    let failed = r.ok("a1", "fails");
    finish(&r, &failed, LOG, Probe::Exited(Some(3)));
    assert_eq!(r.state("a1", &failed), "failed");
    let (_, _, body) = request(
        addr,
        "GET",
        &format!("/api/v1/agents/a1/jobs/{failed}/events"),
        "",
    );
    let events = events_of(&body);
    assert_eq!(types(&events).last(), Some(&"RUN_ERROR"), "{body}");
    assert!(body.contains(r#""code":"failed""#), "{body}");

    let queued = r.ok("a2", "never runs");
    assert_eq!(
        request(
            addr,
            "POST",
            &format!("/api/v1/agents/a2/jobs/{queued}/cancel"),
            ""
        )
        .0,
        200
    );
    let (_, _, body) = request(
        addr,
        "GET",
        &format!("/api/v1/agents/a2/jobs/{queued}/events"),
        "",
    );
    assert_eq!(
        types(&events_of(&body)),
        ["RUN_STARTED", "STATE_SNAPSHOT", "RUN_ERROR"],
        "{body}"
    );
    assert!(body.contains(r#""code":"cancelled""#), "{body}");
}

#[test]
fn a_running_job_streams_live_and_ends_when_it_does() {
    let r = quick();
    let addr = serve(&r);
    let id = r.ok("a1", "live");
    r.jobs.tick();
    assert_eq!(r.state("a1", &id), "running");
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let reader = std::thread::spawn(move || request(addr, "GET", &path, ""));
    // Half a line, then the rest of the log while it runs, then the end.
    let first = &LOG[..LOG.find("Looking").unwrap_or(0)];
    r.fake
        .w()
        .logs
        .insert(id.clone(), first.as_bytes().to_vec());
    std::thread::sleep(Duration::from_millis(100));
    r.fake.w().logs.insert(id.clone(), LOG.as_bytes().to_vec());
    std::thread::sleep(Duration::from_millis(100));
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    let (status, _, body) = reader.join().unwrap_or_else(|_| panic!("reader panicked"));
    assert_eq!(status, 200);
    let events = events_of(&body);
    let t = types(&events);
    assert_eq!(t.first(), Some(&"RUN_STARTED"), "{body}");
    assert_eq!(t.last(), Some(&"RUN_FINISHED"), "{body}");
    assert_eq!(
        t.iter().filter(|e| **e == "TEXT_MESSAGE_CONTENT").count(),
        1,
        "{body}"
    );
    // queued is never seen here; running then succeeded are.
    assert!(
        t.iter().filter(|e| **e == "STATE_SNAPSHOT").count() >= 2,
        "{body}"
    );
    assert!(body.contains(": keep-alive"), "{body}");
}

/// A log of `n` numbered assistant lines, each about 1 KiB.
fn long_log(n: usize) -> String {
    let pad = "x".repeat(1000);
    (1..=n)
        .map(|i| {
            format!(
                r#"{{"type":"assistant","message":{{"id":"m{i}","content":[{{"type":"text","text":"line {i} {pad}"}}]}}}}"#
            ) + "\n"
        })
        .collect()
}

#[test]
fn a_cursor_from_the_live_stream_is_not_replayed_against_a_capped_log() {
    let r = quick();
    let addr = serve(&r);
    let id = r.ok("a1", "long");
    r.jobs.tick();
    let log = long_log(1200);
    assert!(log.len() > jobs::STREAM_CAP);
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let live = path.clone();
    let reader = std::thread::spawn(move || request(addr, "GET", &live, ""));
    r.fake.w().logs.insert(id.clone(), log.into_bytes());
    std::thread::sleep(Duration::from_millis(200));
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    let (_, _, body) = reader.join().unwrap_or_else(|_| panic!("reader panicked"));
    let ids: Vec<u64> = events_of(&body).iter().filter_map(|e| e.1).collect();
    assert_eq!(
        ids.last(),
        Some(&1200),
        "live ids count from the log's start"
    );
    // The VM is gone; only the host's capped copy (its last 1 MiB) is left.
    r.fake.w().logs.remove(&id);

    // A cursor issued while running is refused, not applied to the copy's own line numbers.
    let (status, _, again) = request(addr, "GET", &format!("{path}?after=1100"), "");
    assert_eq!(status, 200);
    assert_eq!(
        types(&events_of(&again)),
        ["RUN_STARTED", "STATE_SNAPSHOT", "RUN_ERROR"],
        "{again}"
    );
    assert!(again.contains(r#""code":"replay_unavailable""#), "{again}");

    // A replay from the start sends the copy without ids, so it hands out no wrong cursor, and
    // says it is only the tail before the outcome.
    let (_, _, all) = request(addr, "GET", &path, "");
    let events = events_of(&all);
    let t = types(&events);
    assert_eq!(&t[t.len() - 2..], ["CUSTOM", "RUN_FINISHED"], "{all}");
    assert!(
        all.contains(r#""name":"log_incomplete""#) && all.contains(r#""value":"capped""#),
        "{all}"
    );
    assert!(events.iter().all(|e| e.1.is_none()), "{all}");
    assert!(
        all.contains("line 1200 ") && !all.contains("line 1 x"),
        "capped"
    );
}

#[test]
fn a_failed_final_read_is_reported_and_the_outcome_kept() {
    let r = quick();
    let addr = serve(&r);
    let id = r.ok("a1", "cut");
    r.jobs.tick();
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let reader = std::thread::spawn(move || request(addr, "GET", &path, ""));
    std::thread::sleep(Duration::from_millis(100));
    // The agent stops as the job ends: the last drain cannot read the log.
    r.fake.w().read_from_fails = true;
    r.fake.w().logs.insert(id.clone(), LOG.as_bytes().to_vec());
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    let (_, _, body) = reader.join().unwrap_or_else(|_| panic!("reader panicked"));
    assert_eq!(r.state("a1", &id), "succeeded");
    let events = events_of(&body);
    let t = types(&events);
    assert_eq!(&t[t.len() - 2..], ["CUSTOM", "RUN_FINISHED"], "{body}");
    assert!(
        body.contains(r#""name":"log_incomplete""#) && body.contains(r#""value":"read_failed""#),
        "{body}"
    );
}

#[test]
fn event_text_is_redacted_with_the_jobs_credential() {
    let r = quick();
    let addr = serve(&r);
    let body = format!(r#"{{"prompt":"go","credential":"{CRED}"}}"#);
    let (status, reply) = r.submit("a1", &body);
    assert_eq!(status, 202, "{reply}");
    let id = field(&reply, "job_id");
    r.jobs.tick();
    let log = format!(
        "{}\n",
        r#"{"type":"assistant","message":{"id":"m","content":[{"type":"text","text":"key SECRET"}]}}"#
            .replace("SECRET", CRED)
    );
    r.fake.w().logs.insert(id.clone(), log.into_bytes());
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let reader = std::thread::spawn(move || request(addr, "GET", &path, ""));
    std::thread::sleep(Duration::from_millis(100));
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    let (_, _, events) = reader.join().unwrap_or_else(|_| panic!("reader panicked"));
    assert!(!events.contains(CRED), "{events}");
    assert!(events.contains("key [credential redacted]"), "{events}");
}

#[test]
fn events_need_jobs_read_for_the_agent() {
    let r = quick();
    let t = scoped(&r.root);
    let addr = serve_with(&r, t.keys.clone());
    let a1 = r.ok("a1", "x");
    let a2 = r.ok("a2", "y");
    let path = |agent: &str, job: &str| format!("/api/v1/agents/{agent}/jobs/{job}/events");
    assert_eq!(
        request_as(addr, &t.read_a1, "GET", &path("a1", &a1), "").0,
        403
    );
    assert_eq!(
        request_as(addr, &t.viewer, "GET", &path("a1", &a1), "").0,
        403
    );
    assert_eq!(
        request_as(addr, &t.jobs_a1, "GET", &path("a2", &a2), "").0,
        404
    );
    assert_eq!(
        request_as(addr, "wrong", "GET", &path("a1", &a1), "").0,
        401
    );
    // Allowed: cancel so the stream ends.
    assert_eq!(
        request(
            addr,
            "POST",
            &format!("/api/v1/agents/a1/jobs/{a1}/cancel"),
            ""
        )
        .0,
        200
    );
    let (status, _, body) = request_as(addr, &t.jobs_a1, "GET", &path("a1", &a1), "");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("RUN_ERROR"), "{body}");
}

#[test]
fn event_streams_are_capped_in_all_and_per_agent() {
    let r = quick();
    let open =
        |a: &str, id: &str| Jobs::events(&r.jobs, &agent(a), &job_id(id), "").map_err(|e| e.status);
    let one = r.ok("a1", "held open");
    let mine: Vec<_> = (0..jobs::MAX_STREAMS_PER_AGENT)
        .map(|_| open("a1", &one))
        .collect();
    assert!(mine.iter().all(Result::is_ok));
    assert_eq!(
        open("a1", &one).map(drop),
        Err(429),
        "one agent's seats are full"
    );
    // Other agents still get seats, up to the overall cap.
    let mut others = Vec::new();
    for i in 0..jobs::MAX_STREAMS - jobs::MAX_STREAMS_PER_AGENT {
        let a = format!("b{i}");
        let _ = r.store.set_state(&agent(&a), State::Running);
        let id = r.ok(&a, "held open");
        others.push(open(&a, &id));
    }
    assert!(others.iter().all(Result::is_ok));
    let _ = r.store.set_state(&agent("c1"), State::Running);
    let last = r.ok("c1", "one too many");
    assert_eq!(open("c1", &last).map(drop), Err(429), "all seats are full");
    drop(mine);
    assert_eq!(
        r.jobs.streams_open(&agent("a1")),
        (jobs::MAX_STREAMS - 2, 0)
    );
    assert!(open("a1", &one).is_ok(), "seats come back");
}

/// Open `path`'s event stream over HTTP as `token`, read until `seen` appears, and keep the
/// connection open.
fn open_stream(addr: SocketAddr, token: &str, path: &str, seen: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap_or_else(|e| panic!("{e}"));
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while !String::from_utf8_lossy(&got).contains(seen) {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => panic!("stream ended early: {}", String::from_utf8_lossy(&got)),
            Ok(n) => got.extend_from_slice(&buf[..n]),
        }
    }
    s
}

fn wait_until(what: &str, ok: impl Fn() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(5), "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_seat_comes_back_when_the_client_goes_away() {
    let r = quick();
    let addr = serve(&r);
    let id = r.ok("a1", "watched");
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let client = open_stream(addr, TOKEN, &path, "STATE_SNAPSHOT");
    assert_eq!(r.jobs.streams_open(&agent("a1")).1, 1);
    drop(client);
    // The next keep-alive fails to write, and the stream is dropped.
    wait_until("the seat is free", || {
        r.jobs.streams_open(&agent("a1")).1 == 0
    });
}

#[test]
fn a_revoked_token_ends_its_open_stream() {
    let r = quick();
    let t = scoped(&r.root);
    let addr = serve_with(&r, t.keys.clone());
    let id = r.ok("a1", "watched");
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let mut client = open_stream(addr, &t.jobs_a1, &path, "STATE_SNAPSHOT");
    assert!(t.file.revoke("jobs-a1").is_ok());
    reload(&t.file, &t.keys);
    let mut rest = String::new();
    let _ = client.read_to_string(&mut rest);
    assert!(!rest.contains("RUN_FINISHED"), "{rest}");
    wait_until("the seat is free", || {
        r.jobs.streams_open(&agent("a1")).1 == 0
    });
}

#[test]
fn a_started_job_without_a_host_copy_ends_as_incomplete() {
    let r = quick();
    let addr = serve(&r);
    let id = r.ok("a1", "cancelled while running");
    r.jobs.tick();
    assert_eq!(r.state("a1", &id), "running");
    let cancel = format!("/api/v1/agents/a1/jobs/{id}/cancel");
    assert_eq!(request(addr, "POST", &cancel, "").0, 200);
    let (_, _, body) = request(
        addr,
        "GET",
        &format!("/api/v1/agents/a1/jobs/{id}/events"),
        "",
    );
    let events = events_of(&body);
    let t = types(&events);
    assert_eq!(&t[t.len() - 2..], ["CUSTOM", "RUN_ERROR"], "{body}");
    assert!(body.contains(r#""value":"no_copy""#), "{body}");
    assert!(body.contains(r#""code":"cancelled""#), "{body}");
}

#[test]
fn a_final_drain_past_its_budget_ends_as_incomplete_and_keeps_the_outcome() {
    let r = quick();
    let addr = serve(&r);
    let id = r.ok("a1", "huge log");
    r.jobs.tick();
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let reader = std::thread::spawn(move || request(addr, "GET", &path, ""));
    std::thread::sleep(Duration::from_millis(100));
    // Lines that make no events, past the 16 MiB the last drain may read, all at once as it ends.
    let line = format!("{{\"type\":\"system\",\"pad\":\"{}\"}}\n", "x".repeat(1000));
    let log = line.repeat(20 * 1024 * 1024 / line.len());
    r.fake.w().logs.insert(id.clone(), log.into_bytes());
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    let (_, _, body) = reader.join().unwrap_or_else(|_| panic!("reader panicked"));
    assert_eq!(r.state("a1", &id), "succeeded");
    let events = events_of(&body);
    let t = types(&events);
    assert_eq!(&t[t.len() - 2..], ["CUSTOM", "RUN_FINISHED"], "{body}");
    assert!(body.contains(r#""value":"read_limit""#), "{body}");
}

#[test]
fn a_final_drain_that_ends_on_a_full_chunk_is_complete() {
    let r = quick();
    let addr = serve(&r);
    let id = r.ok("a1", "exact");
    r.jobs.tick();
    let path = format!("/api/v1/agents/a1/jobs/{id}/events");
    let reader = std::thread::spawn(move || request(addr, "GET", &path, ""));
    std::thread::sleep(Duration::from_millis(100));
    // Exactly one chunk: the read after it finds the end.
    let mut log = vec![b'x'; jobs::EVENTS_CHUNK - 1];
    log.push(b'\n');
    r.fake.w().logs.insert(id.clone(), log);
    r.fake.set(&id, Probe::Exited(Some(0)));
    r.tick();
    let (_, _, body) = reader.join().unwrap_or_else(|_| panic!("reader panicked"));
    assert!(!body.contains("log_incomplete"), "{body}");
    assert_eq!(types(&events_of(&body)).last(), Some(&"RUN_FINISHED"));
}

/// ADR-031: the token routes over HTTP. Only `admin` for `*` sees them; a new token works at once,
/// a revoked one stops at once, answers are never cached, and the last host admin stays.
#[test]
fn token_routes_over_http() {
    use std::os::unix::fs::MetadataExt;
    let r = rig();
    let me = std::fs::metadata("/proc/self").map_or(0, |m| m.uid());
    let file = TokenFile::new(r.root.join("tokens"), me);
    let make = |name: &str, scopes: &str, agents: &str| {
        let scopes = Scopes::parse(scopes).unwrap_or_else(|e| panic!("{e}"));
        let agents = Agents::parse(agents).unwrap_or_else(|e| panic!("{e}"));
        file.create(name, scopes, agents, 1, None)
            .unwrap_or_else(|e| panic!("{e}"))
    };
    let owner = make("owner", "admin", "*");
    let half = make("half", "admin", "a1");
    let keys = Keys::new(Tokens::default());
    reload(&file, &keys);
    let fleet = Fleet::new(Rt, Arc::clone(&r.store));
    let api = Api::new(fleet).with_jobs(r.jobs.clone());
    let hub = Hub::new(NoTerm, r.root.join("history"));
    let admin = Admin::new(TokenFile::new(r.root.join("tokens"), me), keys.clone());
    let app = App::new(api, hub, keys).with_admin(admin);
    let server = Server::bind_shared("127.0.0.1:0".parse().unwrap_or_else(|e| panic!("{e}")), app)
        .unwrap_or_else(|e| panic!("bind: {e}"));
    let addr = server.local_addr().unwrap_or_else(|e| panic!("{e}"));
    std::thread::spawn(move || server.run());

    let (code, head, body) = request_as(addr, &owner, "GET", "/api/v1/tokens", "");
    assert_eq!(code, 200, "{body}");
    assert!(head.contains("cache-control: no-store"));
    assert!(body.contains(r#""name":"half","scopes":["admin"],"agents":["a1"]"#));
    assert_eq!(request_as(addr, &half, "GET", "/api/v1/tokens", "").0, 404);

    let grant = r#"{"scopes":["viewer:read"],"agents":"*","expires":"1h"}"#;
    let (code, head, body) = request_as(addr, &owner, "POST", "/api/v1/tokens/ci", grant);
    assert_eq!(code, 201, "{body}");
    assert!(head.contains("cache-control: no-store"));
    let secret = body.split('"').nth(7).unwrap_or_default().to_owned();
    let (code, _, who) = request_as(addr, &secret, "GET", "/api/v1/whoami", "");
    assert_eq!(code, 200, "in force at once");
    assert!(
        who.starts_with(r#"{"name":"ci","scopes":["viewer:read"]"#),
        "{who}"
    );

    let revoke = |name: &str| {
        request_as(
            addr,
            &owner,
            "DELETE",
            &format!("/api/v1/tokens/{name}"),
            "",
        )
        .0
    };
    assert_eq!(revoke("ci"), 200);
    assert_eq!(
        request_as(addr, &secret, "GET", "/api/v1/whoami", "").0,
        401
    );
    assert_eq!(revoke("owner"), 409, "the last host admin");
    assert_eq!(revoke("nobody"), 404);
}
