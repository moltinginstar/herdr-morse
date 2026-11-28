use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

pub const QUEUE_LIMIT: usize = 32;
const SEEN_LIMIT: usize = 512;
/// How long a new agent's startup waits for its label to be published. A
/// new pane is normally written in the same loop pass that first sees it,
/// or within a few 60 ms passes when a relabel fills the two-write chunk;
/// one rejected write costs its 400 ms RPC deadline plus a two-second
/// backoff, and the engine sees the result at the next read (at most
/// 500 ms later). Five seconds, the local metadata TTL, covers that one
/// retry; a later cue would no longer sound like the agent's start.
pub const STARTUP_LABEL_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Cues {
    pub done: Option<String>,
    pub request: Option<String>,
    pub done_override: Option<String>,
    pub request_override: Option<String>,
    pub global_override: Option<String>,
    pub done_path: Option<String>,
    pub request_path: Option<String>,
}

impl Cues {
    pub fn paths(&self, kind: Kind) -> Vec<String> {
        let (specific, effective, builtin) = match kind {
            Kind::Done => (&self.done_override, &self.done_path, &self.done),
            Kind::Request => (&self.request_override, &self.request_path, &self.request),
            Kind::Startup => return Vec::new(),
        };
        let selected = effective
            .as_ref()
            .or(specific.as_ref())
            .or(self.global_override.as_ref());
        let mut paths = Vec::new();
        for path in [selected, builtin.as_ref()].into_iter().flatten() {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
        paths
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Agent {
    pub key: String,
    pub endpoint: String,
    pub boot_id: String,
    pub agent: Option<String>,
    #[serde(default)]
    pub session: Option<Value>,
    #[serde(default)]
    pub instance: Option<Value>,
    pub label: Option<String>,
    pub status: String,
    pub state_seq: u64,
    pub online: bool,
    #[serde(default)]
    pub baseline: Option<bool>,
    #[serde(default = "yes")]
    pub audio_enabled: bool,
    #[serde(default = "yes")]
    pub local: bool,
}
fn yes() -> bool {
    true
}

impl Agent {
    fn replaced(&self, old: &Self) -> bool {
        matches!((&old.agent, &self.agent), (Some(a), Some(b)) if a != b)
            || self.boot_id != old.boot_id
            || self.endpoint != old.endpoint
            || matches!((&old.instance, &self.instance), (Some(a), Some(b)) if a != b)
            || matches!((&old.session, &self.session), (Some(a), Some(b)) if a != b)
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    Hello {
        protocol: u32,
        client_id: String,
        cues: Cues,
        native_sound_enabled: bool,
    },
    Snapshot {
        revision: u64,
        baseline: bool,
        client_active: bool,
        agents: Vec<Agent>,
    },
    Notification {
        event_id: String,
        key: Option<String>,
        kind: Kind,
        state_seq: Option<u64>,
        revision: u64,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Startup,
    Request,
    Done,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub event_id: String,
    pub key: Option<String>,
    pub kind: Kind,
    pub seq: u64,
    generation: u64,
    epoch: u64,
    created: Instant,
}

impl Job {
    pub fn expired(&self) -> bool {
        self.created.elapsed() > Duration::from_secs(15)
    }
}

#[derive(Clone)]
pub struct Resolved {
    pub label: Option<String>,
    pub revision: u64,
    pub cues: Cues,
}

pub struct State {
    pub hello: bool,
    pub native_sound: bool,
    pub active: bool,
    pub shutdown: bool,
    pub revision: u64,
    pub cues: Cues,
    pub queue: VecDeque<Job>,
    /// Startups admitted before their label was published, oldest first.
    waiting: VecDeque<Job>,
    agents: HashMap<String, (Agent, u64)>,
    initialized: bool,
    seen: VecDeque<String>,
    pending: HashSet<String>,
    next_generation: u64,
    epoch: u64,
    local_only: bool,
}

impl State {
    pub fn new(local_only: bool) -> Self {
        Self {
            hello: false,
            native_sound: true,
            active: false,
            shutdown: false,
            revision: 0,
            cues: Cues::default(),
            queue: VecDeque::new(),
            waiting: VecDeque::new(),
            agents: HashMap::new(),
            initialized: false,
            seen: VecDeque::new(),
            pending: HashSet::new(),
            next_generation: 0,
            epoch: 0,
            local_only,
        }
    }

    fn remember(&mut self, id: &str) -> bool {
        if self.seen.iter().any(|seen| seen == id) {
            return false;
        }
        if self.seen.len() == SEEN_LIMIT {
            self.seen.pop_front();
        }
        self.seen.push_back(id.to_owned());
        true
    }

    fn enqueue(&mut self, job: Job) -> &'static str {
        if job.event_id.len() > 4096
            || serde_json::to_string(&job.event_id).map_or(true, |id| id.len() > 4096)
        {
            return "event_id_too_large";
        }
        if self.seen.contains(&job.event_id) || !self.pending.insert(job.event_id.clone()) {
            return "duplicate";
        }
        if job.kind == Kind::Startup {
            self.release(job);
        } else {
            self.push_pending(job);
        }
        "queued"
    }

    /// Queues an admitted startup once its label is published, keeps it
    /// waiting for one until `STARTUP_LABEL_WAIT`, and otherwise drops it.
    fn release(&mut self, job: Job) {
        match self.current(&job) {
            _ if job.created.elapsed() > STARTUP_LABEL_WAIT => self.abandon(&job),
            Some(current) if current.label.is_some() => self.push_pending(job),
            Some(_) => {
                if self.waiting.len() == QUEUE_LIMIT
                    && let Some(evicted) = self.waiting.pop_front()
                {
                    self.pending.remove(&evicted.event_id);
                }
                self.waiting.push_back(job);
            }
            _ => self.abandon(&job),
        }
    }

    /// Startups still waiting for a label.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    fn push_pending(&mut self, job: Job) {
        if self.queue.len() == QUEUE_LIMIT
            && let Some(evicted) = self.queue.pop_front()
        {
            self.pending.remove(&evicted.event_id);
        }
        self.queue.push_back(job);
    }

    pub fn complete(&mut self, job: &Job) {
        self.pending.remove(&job.event_id);
        self.remember(&job.event_id);
    }

    pub fn abandon(&mut self, job: &Job) {
        self.pending.remove(&job.event_id);
    }

    pub fn retry(&mut self, job: Job) -> bool {
        if job.expired() || self.resolve(&job).is_none() {
            self.abandon(&job);
            return false;
        }
        if self.seen.contains(&job.event_id)
            || self
                .queue
                .iter()
                .any(|queued| queued.event_id == job.event_id)
        {
            return false;
        }
        self.pending.insert(job.event_id.clone());
        self.push_pending(job);
        true
    }

    pub fn apply(&mut self, message: Message) -> Result<&'static str, String> {
        if self.shutdown {
            return Err("helper state already shut down".into());
        }
        match message {
            Message::Hello {
                protocol,
                client_id,
                cues,
                native_sound_enabled,
            } => {
                if self.hello || protocol != 1 || client_id.is_empty() {
                    return Err("invalid/repeated protocol hello".into());
                }
                self.hello = true;
                self.cues = cues;
                self.native_sound = native_sound_enabled;
                Ok(if native_sound_enabled {
                    "native_sound_guard"
                } else {
                    "hello"
                })
            }
            Message::Shutdown => {
                self.shutdown = true;
                self.queue.clear();
                self.waiting.clear();
                self.pending.clear();
                Ok("shutdown")
            }
            _ if !self.hello => Err("hello required before state".into()),
            Message::Snapshot {
                revision,
                baseline,
                client_active,
                agents,
            } => {
                if revision < self.revision {
                    return Ok("stale_snapshot");
                }
                if agents.len() > 16_384 {
                    return Err("snapshot exceeds 16384 agents".into());
                }
                let mut keys = HashSet::new();
                for a in &agents {
                    if a.key.is_empty()
                        || !keys.insert(a.key.clone())
                        || a.label
                            .as_deref()
                            .is_some_and(|l| !crate::pcm::valid_label(l))
                    {
                        return Err("snapshot has duplicate/empty key or invalid label".into());
                    }
                }
                let initial = !self.initialized;
                let universal_baseline =
                    initial || (baseline && !agents.iter().any(|a| a.baseline.is_some()));
                self.initialized = true;
                self.revision = revision;
                self.active = client_active;
                if universal_baseline {
                    self.epoch += 1;
                }
                let mut next = HashMap::new();
                let mut starts = Vec::new();
                for mut a in agents {
                    let agent_baseline = initial || a.baseline.unwrap_or(baseline);
                    let old = self.agents.get(&a.key);
                    let replaced = old.is_none_or(|(old, _)| a.replaced(old));
                    if !replaced {
                        let (old, _) = old.ok_or("missing tracked instance")?;
                        if a.agent.is_none() {
                            a.agent = old.agent.clone();
                        }
                        if a.session.is_none() {
                            a.session = old.session.clone();
                        }
                        if a.instance.is_none() {
                            a.instance = old.instance.clone();
                        }
                    }
                    let generation = if replaced || agent_baseline {
                        self.next_generation += 1;
                        self.next_generation
                    } else {
                        let (_, generation) = old.ok_or("missing tracked instance")?;
                        *generation
                    };
                    if replaced
                        && !agent_baseline
                        && a.online
                        && a.audio_enabled
                        && (!self.local_only || a.local)
                    {
                        let id = format!(
                            "startup/{}/{}/{}/observed-seq:{}",
                            a.key,
                            a.agent.as_deref().unwrap_or("unknown"),
                            a.instance
                                .as_ref()
                                .or(a.session.as_ref())
                                .unwrap_or(&Value::Null),
                            a.state_seq
                        );
                        starts.push(Job {
                            event_id: id,
                            key: Some(a.key.clone()),
                            kind: Kind::Startup,
                            seq: a.state_seq,
                            generation,
                            epoch: self.epoch,
                            created: Instant::now(),
                        });
                    }
                    next.insert(a.key.clone(), (a, generation));
                }
                self.agents = next;
                if universal_baseline || self.native_sound {
                    for job in self.queue.drain(..).chain(self.waiting.drain(..)) {
                        self.pending.remove(&job.event_id);
                    }
                }
                for job in std::mem::take(&mut self.waiting) {
                    self.release(job);
                }
                if !self.native_sound {
                    for job in starts {
                        self.enqueue(job);
                    }
                }
                let pending = std::mem::take(&mut self.queue);
                for job in pending {
                    if !job.expired() && self.resolve(&job).is_some() {
                        self.queue.push_back(job);
                    } else {
                        self.abandon(&job);
                    }
                }
                Ok("snapshot")
            }
            Message::Notification {
                event_id,
                key,
                kind,
                state_seq,
                revision,
            } => {
                if kind == Kind::Startup {
                    return Err("startup is snapshot-derived, not a notification kind".into());
                }
                if event_id.is_empty() || event_id.len() > 4096 {
                    return Err("invalid event id".into());
                }
                if revision > self.revision || self.native_sound {
                    return Ok("ineligible_notification");
                }
                if key.is_some() && state_seq.is_none() {
                    return Ok("missing_target_sequence");
                }
                let state_seq = state_seq.unwrap_or(0);
                let generation = match key.as_ref() {
                    Some(key) => match self.agents.get(key) {
                        Some((_, g)) => *g,
                        None => return Ok("retired_notification"),
                    },
                    None => 0,
                };
                let job = Job {
                    event_id,
                    key,
                    kind,
                    seq: state_seq,
                    generation,
                    epoch: self.epoch,
                    created: Instant::now(),
                };
                if self.resolve(&job).is_none() {
                    return Ok("stale_notification");
                }
                let target = (job.key.clone(), job.generation);
                let decision = self.enqueue(job);
                // The agent's first request or finish supersedes a startup
                // still waiting for its label: it must not play after it.
                if decision == "queued" && target.0.is_some() {
                    let pending = &mut self.pending;
                    self.waiting.retain(|waiting| {
                        let superseded =
                            (&waiting.key, waiting.generation) == (&target.0, target.1);
                        if superseded {
                            pending.remove(&waiting.event_id);
                        }
                        !superseded
                    });
                }
                Ok(decision)
            }
        }
    }

    pub fn resolve(&self, job: &Job) -> Option<Resolved> {
        self.current(job)
            .filter(|current| job.kind != Kind::Startup || current.label.is_some())
    }

    /// The job's current label and cues, or `None` once it is stale; a
    /// startup may still lack its label.
    fn current(&self, job: &Job) -> Option<Resolved> {
        if job.epoch != self.epoch || self.shutdown || !self.hello || self.native_sound {
            return None;
        }
        let label = if let Some(key) = &job.key {
            let (agent, generation) = self.agents.get(key)?;
            if *generation != job.generation
                || !agent.online
                || !agent.audio_enabled
                || (self.local_only && !agent.local)
            {
                return None;
            }
            if job.kind != Kind::Startup
                && (agent.state_seq != job.seq || agent.status.eq_ignore_ascii_case("working"))
            {
                return None;
            }
            agent.label.clone()
        } else {
            None
        };
        Some(Resolved {
            label,
            revision: self.revision,
            cues: self.cues.clone(),
        })
    }
}

pub fn lock(state: &std::sync::Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.shutdown = true;
            guard.queue.clear();
            guard
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn apply(s: &mut State, v: Value) -> &'static str {
        s.apply(serde_json::from_value(v).unwrap()).unwrap()
    }
    fn agent(key: &str, label: Value, seq: u64, status: &str) -> Value {
        json!({"key":key,"endpoint":"local","boot_id":"boot","agent":"claude","label":label,"status":status,"state_seq":seq,"online":true})
    }
    fn snapshot(s: &mut State, rev: u64, baseline: bool, a: Vec<Value>) {
        apply(
            s,
            json!({"type":"snapshot","revision":rev,"baseline":baseline,"client_active":true,"agents":a}),
        );
    }
    fn state() -> State {
        let mut s = State::new(false);
        apply(
            &mut s,
            json!({"type":"hello","protocol":1,"client_id":"test","cues":{},"native_sound_enabled":false}),
        );
        s
    }
    #[test]
    fn baseline_silent_new_start_once_then_request_and_live_relabel() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![agent("old", json!("A"), 1, "idle")]);
        assert!(s.queue.is_empty());
        snapshot(
            &mut s,
            2,
            false,
            vec![
                agent("old", json!("A"), 1, "idle"),
                agent("new", json!("B"), 2, "blocked"),
            ],
        );
        assert_eq!(s.queue.len(), 1);
        let n = json!({"type":"notification","event_id":"request2","key":"new","kind":"request","state_seq":2,"revision":2});
        assert_eq!(apply(&mut s, n.clone()), "queued");
        assert_eq!(apply(&mut s, n), "duplicate");
        assert_eq!(s.queue[0].kind, Kind::Startup);
        assert_eq!(s.queue[1].kind, Kind::Request);
        snapshot(
            &mut s,
            3,
            false,
            vec![agent("new", json!("A"), 2, "blocked")],
        );
        assert_eq!(s.resolve(&s.queue[1]).unwrap().label.as_deref(), Some("A"));
        snapshot(
            &mut s,
            4,
            false,
            vec![agent("new", json!("A"), 3, "working")],
        );
        assert_eq!(s.queue.len(), 1);
        snapshot(&mut s, 5, false, vec![]);
        assert!(s.queue.is_empty());
    }
    #[test]
    fn hidden_keeps_original_cue_native_guard_and_reattach_clear() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![agent("a", Value::Null, 2, "blocked")]);
        let n = json!({"type":"notification","event_id":"n","key":"a","kind":"request","state_seq":2,"revision":1});
        apply(&mut s, n.clone());
        assert_eq!(s.queue.len(), 1);
        assert!(s.resolve(&s.queue[0]).unwrap().label.is_none());
        snapshot(&mut s, 2, true, vec![agent("a", Value::Null, 2, "blocked")]);
        assert!(s.queue.is_empty());
        s.native_sound = true;
        assert_eq!(apply(&mut s, n), "ineligible_notification");
    }
    #[test]
    fn late_session_enriches_without_restart_replacement_restarts_and_queue_bounded() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![agent("a", json!("A"), 1, "blocked")]);
        let mut a = agent("a", json!("A"), 1, "blocked");
        a["session"] = json!({"value":"one"});
        snapshot(&mut s, 2, false, vec![a.clone()]);
        assert!(s.queue.is_empty());
        a["session"] = json!({"value":"two"});
        snapshot(&mut s, 3, false, vec![a]);
        assert_eq!(s.queue.len(), 1);
        for i in 0..100 {
            apply(
                &mut s,
                json!({"type":"notification","event_id":format!("n{i}"),"key":"a","kind":"request","state_seq":1,"revision":3}),
            );
        }
        assert_eq!(s.queue.len(), QUEUE_LIMIT);
    }
    #[test]
    fn background_focus_is_not_detachment_and_muted_startup_is_silent() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![]);
        let mut muted = agent("muted", json!("A"), 1, "working");
        muted["audio_enabled"] = json!(false);
        apply(
            &mut s,
            json!({"type":"snapshot","revision":2,"baseline":false,"client_active":false,"agents":[muted,agent("a",json!("B"),2,"blocked")]}),
        );
        assert_eq!(s.queue.len(), 1);
        assert!(s.resolve(&s.queue[0]).is_some());
        assert_eq!(
            apply(
                &mut s,
                json!({"type":"notification","event_id":"background","key":"a","kind":"request","state_seq":2,"revision":2})
            ),
            "queued"
        );
        assert_eq!(
            apply(
                &mut s,
                json!({"type":"notification","event_id":"custom","key":null,"kind":"done","state_seq":null,"revision":2})
            ),
            "queued"
        );
    }
    #[test]
    fn remote_baseline_does_not_suppress_simultaneous_local_birth() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![]);
        let mut remote = agent("remote", json!("A"), 1, "working");
        remote["endpoint"] = json!("ssh");
        remote["baseline"] = json!(true);
        let mut local = agent("local", json!("B"), 1, "working");
        local["baseline"] = json!(false);
        snapshot(&mut s, 2, true, vec![remote, local]);
        assert_eq!(s.queue.len(), 1);
        assert_eq!(s.queue[0].key.as_deref(), Some("local"));
    }
    #[test]
    fn nullable_baseline_enrichment_is_silent_and_uncertainty_retains_identity() {
        let mut s = state();
        let mut pending = agent("pending", json!("A"), 1, "working");
        pending["agent"] = Value::Null;
        snapshot(&mut s, 1, true, vec![pending.clone()]);
        let generation = s.agents["pending"].1;
        pending["agent"] = json!("pi");
        snapshot(&mut s, 2, false, vec![pending.clone()]);
        assert!(s.queue.is_empty());
        assert_eq!(s.agents["pending"].1, generation);
        pending["agent"] = Value::Null;
        snapshot(&mut s, 3, false, vec![pending.clone()]);
        assert_eq!(s.agents["pending"].0.agent.as_deref(), Some("pi"));
        assert_eq!(s.agents["pending"].1, generation);
        pending["agent"] = json!("claude");
        snapshot(&mut s, 4, false, vec![pending]);
        assert_ne!(s.agents["pending"].1, generation);
        assert_eq!(s.queue.len(), 1);
    }

    #[test]
    fn new_nullable_agent_starts_once_and_enrichment_preserves_other_audio() {
        let mut s = state();
        snapshot(
            &mut s,
            1,
            true,
            vec![agent("old", json!("A"), 7, "blocked")],
        );
        let notification = json!({"type":"notification","event_id":"old-request","key":"old","kind":"request","state_seq":7,"revision":1});
        assert_eq!(apply(&mut s, notification), "queued");
        let old_job = s.queue.pop_front().unwrap();
        let mut pending = agent("pending", json!("B"), 8, "working");
        pending["agent"] = Value::Null;
        snapshot(
            &mut s,
            2,
            false,
            vec![agent("old", json!("A"), 7, "blocked"), pending.clone()],
        );
        assert_eq!(s.queue.len(), 1);
        let startup = s.queue.pop_front().unwrap();
        assert_eq!(startup.kind, Kind::Startup);
        s.complete(&startup);
        for (revision, identity) in [(3, json!("pi")), (4, Value::Null), (5, json!("pi"))] {
            pending["agent"] = identity;
            pending["state_seq"] = json!(revision + 10);
            snapshot(
                &mut s,
                revision,
                false,
                vec![agent("old", json!("A"), 7, "blocked"), pending.clone()],
            );
            assert!(s.queue.is_empty());
            assert!(s.resolve(&old_job).is_some());
            assert!(s.resolve(&startup).is_some());
        }
    }

    #[test]
    fn relabelled_inflight_job_retries_until_delivery_then_deduplicates() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![agent("a", json!("B"), 2, "blocked")]);
        let notification = json!({"type":"notification","event_id":"retry","key":"a","kind":"request","state_seq":2,"revision":1});
        assert_eq!(apply(&mut s, notification.clone()), "queued");
        for revision in 2..5 {
            let job = s.queue.pop_front().unwrap();
            assert_eq!(apply(&mut s, notification.clone()), "duplicate");
            snapshot(
                &mut s,
                revision,
                false,
                vec![agent(
                    "a",
                    json!(if revision % 2 == 0 { "A" } else { "B" }),
                    2,
                    "blocked",
                )],
            );
            assert!(s.retry(job));
            assert_eq!(s.queue.len(), 1);
        }
        let job = s.queue.pop_front().unwrap();
        assert_eq!(s.resolve(&job).unwrap().label.as_deref(), Some("A"));
        s.complete(&job);
        assert_eq!(apply(&mut s, notification), "duplicate");
        assert!(!s.retry(job));
    }

    #[test]
    fn failed_delivery_releases_admission_and_invalid_jobs_cannot_retry() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![agent("a", json!("A"), 2, "blocked")]);
        let notification = json!({"type":"notification","event_id":"failed-spawn","key":"a","kind":"request","state_seq":2,"revision":1});
        assert_eq!(apply(&mut s, notification.clone()), "queued");
        let job = s.queue.pop_front().unwrap();
        s.abandon(&job);
        assert_eq!(apply(&mut s, notification), "queued");
        let job = s.queue.pop_front().unwrap();
        snapshot(&mut s, 2, false, vec![agent("a", json!("A"), 3, "working")]);
        assert!(!s.retry(job));
        assert!(s.pending.is_empty());
        snapshot(&mut s, 3, false, vec![agent("a", json!("A"), 4, "blocked")]);
        apply(
            &mut s,
            json!({"type":"notification","event_id":"retired","key":"a","kind":"request","state_seq":4,"revision":3}),
        );
        let job = s.queue.pop_front().unwrap();
        snapshot(&mut s, 4, false, vec![]);
        assert!(!s.retry(job));
        assert!(s.queue.is_empty());
        assert!(s.pending.is_empty());
    }

    #[test]
    fn expired_and_evicted_jobs_do_not_leave_false_delivery_receipts() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![agent("a", json!("A"), 2, "blocked")]);
        let notification = json!({"type":"notification","event_id":"evicted","key":"a","kind":"request","state_seq":2,"revision":1});
        apply(&mut s, notification.clone());
        for i in 0..QUEUE_LIMIT {
            apply(
                &mut s,
                json!({"type":"notification","event_id":format!("n{i}"),"key":"a","kind":"request","state_seq":2,"revision":1}),
            );
        }
        assert_eq!(apply(&mut s, notification), "queued");
        let mut job = s.queue.pop_back().unwrap();
        job.created = Instant::now() - Duration::from_secs(16);
        assert!(!s.retry(job));
        assert!(!s.pending.contains("evicted"));
        assert!(!s.seen.contains(&"evicted".to_owned()));
    }

    #[test]
    fn startup_waits_for_a_late_label_then_plays_once() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![]);
        // Herdr lists the agent before its letter is published.
        snapshot(
            &mut s,
            2,
            false,
            vec![agent("a", Value::Null, 3, "working")],
        );
        snapshot(&mut s, 3, false, vec![agent("a", Value::Null, 4, "idle")]);
        assert!(s.queue.is_empty());
        assert_eq!(s.waiting(), 1);
        snapshot(&mut s, 4, false, vec![agent("a", json!("A"), 4, "idle")]);
        assert_eq!(s.waiting(), 0);
        assert_eq!(s.queue.len(), 1);
        assert_eq!(s.queue[0].kind, Kind::Startup);
        assert_eq!(s.resolve(&s.queue[0]).unwrap().label.as_deref(), Some("A"));
        snapshot(&mut s, 5, false, vec![agent("a", json!("A"), 4, "idle")]);
        assert_eq!(s.queue.len(), 1);
        let job = s.queue.pop_front().unwrap();
        s.complete(&job);
        snapshot(&mut s, 6, false, vec![agent("a", json!("A"), 5, "working")]);
        assert!(s.queue.is_empty());
        assert_eq!(s.waiting(), 0);
        assert!(s.pending.is_empty());
    }

    #[test]
    fn startup_without_a_label_is_dropped_at_the_deadline_or_when_the_agent_goes() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![]);
        snapshot(
            &mut s,
            2,
            false,
            vec![agent("late", Value::Null, 1, "working")],
        );
        s.waiting[0].created = Instant::now() - STARTUP_LABEL_WAIT + Duration::from_millis(500);
        snapshot(
            &mut s,
            3,
            false,
            vec![agent("late", Value::Null, 1, "working")],
        );
        assert_eq!(s.waiting(), 1);
        s.waiting[0].created = Instant::now() - STARTUP_LABEL_WAIT - Duration::from_millis(1);
        snapshot(
            &mut s,
            4,
            false,
            vec![agent("late", json!("A"), 1, "working")],
        );
        assert!(s.queue.is_empty());
        assert_eq!(s.waiting(), 0);
        assert!(s.pending.is_empty());

        snapshot(
            &mut s,
            5,
            false,
            vec![agent("gone", Value::Null, 1, "working")],
        );
        assert_eq!(s.waiting(), 1);
        snapshot(&mut s, 6, false, vec![]);
        assert_eq!(s.waiting(), 0);
        assert!(s.pending.is_empty());

        let replaced = |name: &str| {
            let mut a = agent("pane", Value::Null, 1, "working");
            a["agent"] = json!(name);
            a
        };
        snapshot(&mut s, 7, false, vec![replaced("codex")]);
        let first = s.waiting[0].event_id.clone();
        let mut next = replaced("claude");
        next["label"] = json!("A");
        snapshot(&mut s, 8, false, vec![next]);
        assert_eq!(s.waiting(), 0);
        assert_eq!(s.queue.len(), 1);
        assert_ne!(s.queue[0].event_id, first);
        assert!(!s.pending.contains(&first));

        snapshot(
            &mut s,
            9,
            false,
            vec![agent("reconnect", Value::Null, 1, "working")],
        );
        assert_eq!(s.waiting(), 1);
        snapshot(
            &mut s,
            10,
            true,
            vec![agent("reconnect", json!("A"), 1, "working")],
        );
        assert_eq!(s.waiting(), 0);
        assert!(s.queue.is_empty());

        snapshot(
            &mut s,
            11,
            false,
            vec![agent("guarded", Value::Null, 1, "working")],
        );
        assert_eq!(s.waiting(), 1);
        s.native_sound = true;
        snapshot(
            &mut s,
            12,
            false,
            vec![agent("guarded", json!("A"), 1, "working")],
        );
        assert_eq!(s.waiting(), 0);
        assert!(s.queue.is_empty());
        assert!(s.pending.is_empty());
    }

    #[test]
    fn a_request_or_finish_supersedes_a_startup_still_waiting_for_its_label() {
        let mut s = state();
        snapshot(&mut s, 1, true, vec![]);
        snapshot(
            &mut s,
            2,
            false,
            vec![
                agent("a", Value::Null, 1, "working"),
                agent("b", Value::Null, 1, "working"),
            ],
        );
        assert_eq!(s.waiting(), 2);
        snapshot(
            &mut s,
            3,
            false,
            vec![
                agent("a", Value::Null, 2, "done"),
                agent("b", Value::Null, 1, "working"),
            ],
        );
        let done = json!({"type":"notification","event_id":"done-a","key":"a","kind":"done","state_seq":2,"revision":3});
        assert_eq!(apply(&mut s, done), "queued");
        assert_eq!(s.waiting(), 1);
        assert_eq!(s.queue.len(), 1);
        assert!(s.resolve(&s.queue[0]).unwrap().label.is_none());
        snapshot(
            &mut s,
            4,
            false,
            vec![
                agent("a", json!("A"), 2, "done"),
                agent("b", json!("B"), 1, "working"),
            ],
        );
        let kinds: Vec<_> = s.queue.iter().map(|j| (j.key.as_deref(), j.kind)).collect();
        assert_eq!(kinds, [(Some("a"), Kind::Done), (Some("b"), Kind::Startup)]);
        assert_eq!(s.resolve(&s.queue[0]).unwrap().label.as_deref(), Some("A"));
    }

    #[test]
    fn cue_specific_global_builtin_precedence() {
        let cues:Cues=serde_json::from_value(json!({"done":"builtin","done_override":"specific","global_override":"global","request":"request"})).unwrap();
        assert_eq!(cues.paths(Kind::Done), ["specific", "builtin"]);
        assert_eq!(cues.paths(Kind::Request), ["global", "request"]);
        let cues: Cues = serde_json::from_value(json!({"done":"builtin","done_path":"effective","done_override":"specific","global_override":"global"})).unwrap();
        assert_eq!(cues.paths(Kind::Done), ["effective", "builtin"]);
        let cues: Cues =
            serde_json::from_value(json!({"done":"builtin","done_override":"builtin"})).unwrap();
        assert_eq!(cues.paths(Kind::Done), ["builtin"]);
        assert!(cues.paths(Kind::Startup).is_empty());
    }
}
