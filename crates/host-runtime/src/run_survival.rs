use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use uuid::Uuid;

const DEFAULT_CAP: usize = 2048;

#[derive(Debug, Clone)]
pub struct ActiveRun {
    pub session_id: String,
    pub run_id: Uuid,
    pub last_host_seq: u64,
    pub buffered: VecDeque<Value>,
    pub disconnected_at: Option<Instant>,
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunSnapshot {
    pub session_id: String,
    pub run_id: Uuid,
    pub last_host_seq: u64,
}

#[derive(Debug)]
pub struct ActiveRuns {
    runs: HashMap<String, ActiveRun>,
    next_host_seq: u64,
    cap: usize,
    grace: Duration,
}

impl ActiveRuns {
    pub fn new(grace: Duration) -> Self {
        Self::with_capacity(grace, DEFAULT_CAP)
    }
    pub fn with_capacity(grace: Duration, cap: usize) -> Self {
        Self {
            runs: HashMap::new(),
            next_host_seq: 0,
            cap: cap.max(1),
            grace,
        }
    }
    pub fn register(&mut self, session_id: impl Into<String>, run_id: Uuid) {
        let session_id = session_id.into();
        self.runs.insert(
            session_id.clone(),
            ActiveRun {
                session_id,
                run_id,
                last_host_seq: 0,
                buffered: VecDeque::new(),
                disconnected_at: None,
                cancel_requested: false,
            },
        );
    }
    pub fn remove(&mut self, session_id: &str) -> Option<ActiveRun> {
        self.runs.remove(session_id)
    }
    pub fn disconnect(&mut self) {
        let now = Instant::now();
        for run in self.runs.values_mut() {
            run.disconnected_at = Some(now);
        }
    }
    pub fn push_event(&mut self, session_id: &str, mut event: Value) -> Option<Value> {
        let run = self.runs.get_mut(session_id)?;
        if matches!(
            event["type"].as_str(),
            Some("session_update" | "agent_status" | "agent_models")
        ) {
            self.next_host_seq = self.next_host_seq.saturating_add(1);
            run.last_host_seq = self.next_host_seq;
            event["host_seq"] = json!(run.last_host_seq);
        }
        if run.disconnected_at.is_some() {
            if run.buffered.len() >= self.cap {
                run.buffered.pop_front();
            }
            run.buffered.push_back(event);
            None
        } else {
            Some(event)
        }
    }
    pub fn sync(&mut self) -> (Vec<Value>, Vec<Value>) {
        let mut sync = Vec::new();
        let mut frames = Vec::new();
        for run in self.runs.values_mut() {
            sync.push(json!({"session_id":run.session_id,"run_id":run.run_id,"last_host_seq":run.last_host_seq}));
            frames.extend(run.buffered.drain(..));
            run.disconnected_at = None;
        }
        (sync, frames)
    }
    pub fn snapshots(&self) -> Vec<RunSnapshot> {
        self.runs
            .values()
            .map(|run| RunSnapshot {
                session_id: run.session_id.clone(),
                run_id: run.run_id,
                last_host_seq: run.last_host_seq,
            })
            .collect()
    }
    pub fn expired(&self) -> bool {
        self.runs.values().any(|run| {
            run.disconnected_at
                .is_some_and(|at| at.elapsed() >= self.grace)
        })
    }
    pub fn expire_and_cancel(&mut self) -> Vec<RunSnapshot> {
        if !self.expired() {
            return Vec::new();
        }
        self.cancel_all()
    }
    pub fn cancel_all(&mut self) -> Vec<RunSnapshot> {
        let snapshots = self.snapshots();
        for run in self.runs.values_mut() {
            run.cancel_requested = true;
        }
        snapshots
    }
    pub fn is_cancel_requested(&self, session_id: &str) -> bool {
        self.runs
            .get(session_id)
            .is_some_and(|run| run.cancel_requested)
    }
    pub fn len(&self) -> usize {
        self.runs.len()
    }
}

pub fn host_runs_sync(runs: &[RunSnapshot]) -> Value {
    json!({"type":"host_runs_sync","active_runs":runs.iter().map(|run| json!({"session_id":run.session_id,"run_id":run.run_id,"last_host_seq":run.last_host_seq})).collect::<Vec<_>>()})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn buffers_monotonic_frames_and_flushes() {
        let mut active = ActiveRuns::with_capacity(Duration::from_secs(90), 2);
        let id = Uuid::new_v4();
        active.register("s", id);
        active.disconnect();
        assert!(active
            .push_event("s", json!({"type":"session_update"}))
            .is_none());
        assert!(active
            .push_event("s", json!({"type":"agent_status"}))
            .is_none());
        let (sync, frames) = active.sync();
        assert_eq!(sync[0]["last_host_seq"], 2);
        assert_eq!(frames[0]["host_seq"], 1);
        assert_eq!(frames[1]["host_seq"], 2);
    }
}
