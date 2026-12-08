//! Native swarm session and agent liveness registry.

use super::*;

/// Registration descriptor for one subagent inside a live swarm session.
#[derive(Clone)]
pub struct SwarmAgentState {
    pub agent_id: String,
    pub role: String,
    pub status: String,
    pub cancel: CancelToken,
}

/// Registration descriptor for one live swarm session hosted in this process.
#[derive(Clone)]
pub struct SwarmSessionState {
    pub owner_user_id: u64,
    pub swarm_id: String,
    pub swarm_run_id: String,
    pub task_aliases: Vec<String>,
    pub active: bool,
    pub terminated: bool,
    pub awaiting_continue: bool,
    pub cancel: CancelToken,
    pub agents: Vec<SwarmAgentState>,
}

/// Owner-scoped registry of live swarm sessions for `swarm_status`,
/// `swarm_abort`, `swarm_agent_stop`, and `background_activity`.
#[derive(Default)]
pub struct SwarmSessionRegistry {
    pub(super) active: Mutex<LiveSwarmSessions>,
}

#[derive(Default)]
pub(super) struct LiveSwarmSessions {
    sessions: HashMap<(u64, String), SwarmSessionState>,
    // The local worker registrations that can emit settlement wakeups.
    native_members: HashMap<(u64, String), std::collections::BTreeSet<String>>,
}

impl SwarmSessionRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn register(&self, session: SwarmSessionState) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (session.owner_user_id, session.swarm_id.clone());
        active.native_members.remove(&key);
        active.sessions.insert(key, session);
    }

    pub(crate) fn register_native_member(&self, mut session: SwarmSessionState, agent_id: &str) {
        let Some(index) = session
            .agents
            .iter()
            .position(|agent| agent.agent_id == agent_id)
        else {
            return;
        };
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (session.owner_user_id, session.swarm_id.clone());
        let Some(current) = active
            .sessions
            .get_mut(&key)
            .filter(|entry| entry.swarm_run_id == session.swarm_run_id)
        else {
            active.sessions.insert(key.clone(), session);
            active
                .native_members
                .insert(key, [agent_id.to_owned()].into());
            return;
        };
        for alias in session.task_aliases {
            if !current.task_aliases.contains(&alias) {
                current.task_aliases.push(alias);
            }
        }
        let mut member = session.agents.remove(index);
        if current.terminated {
            drop(active);
            member.cancel.cancel("swarm_abort");
            return;
        }
        let Some(previous) = current
            .agents
            .iter_mut()
            .find(|agent| agent.agent_id == agent_id)
        else {
            return;
        };
        // A sibling can expose this member's durable start before its own token
        // is registered. Preserve a Stop already accepted against that roster.
        let accepted_stop = (previous.status == "stopped").then(|| {
            member.status = previous.status.clone();
            member.cancel.clone()
        });
        *previous = member;
        active
            .native_members
            .entry(key)
            .or_default()
            .insert(agent_id.to_owned());
        drop(active);
        if let Some(cancel) = accepted_stop {
            cancel.cancel("swarm_agent_stop");
        }
    }

    pub(crate) fn settle_native_member(
        &self,
        owner_user_id: u64,
        swarm_id: &str,
        run: &str,
        agent_id: &str,
        status: &str,
    ) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (owner_user_id, swarm_id.to_owned());
        if let Some(agent) = active
            .sessions
            .get_mut(&key)
            .filter(|session| session.swarm_run_id == run)
            .and_then(|session| {
                session
                    .agents
                    .iter_mut()
                    .find(|agent| agent.agent_id == agent_id)
            })
        {
            agent.status = status.to_owned();
            if let Some(members) = active.native_members.get_mut(&key) {
                members.remove(agent_id);
            }
        }
    }

    pub fn unregister(&self, owner_user_id: u64, swarm_id: &str) -> bool {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (owner_user_id, swarm_id.to_owned());
        active.native_members.remove(&key);
        active.sessions.remove(&key).is_some()
    }

    pub(crate) fn unregister_run(&self, owner_user_id: u64, swarm_id: &str, run: &str) -> bool {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (owner_user_id, swarm_id.to_owned());
        if active
            .sessions
            .get(&key)
            .is_some_and(|session| session.swarm_run_id == run)
        {
            active.native_members.remove(&key);
            active.sessions.remove(&key);
            return true;
        }
        false
    }

    fn find_owned_mut<'a>(
        map: &'a mut HashMap<(u64, String), SwarmSessionState>,
        owner_user_id: u64,
        key: &str,
    ) -> Option<&'a mut SwarmSessionState> {
        let exact = (owner_user_id, key.to_owned());
        if map.contains_key(&exact) {
            return map.get_mut(&exact);
        }
        let mut candidates = map.values_mut().filter(|s| {
            s.owner_user_id == owner_user_id
                && !s.terminated
                && (s.swarm_run_id == key || s.task_aliases.iter().any(|alias| alias == key))
        });
        let session = candidates.next()?;
        candidates.next().is_none().then_some(session)
    }

    fn project_status(session: &SwarmSessionState) -> Value {
        let agents: Vec<Value> = session
            .agents
            .iter()
            .map(|a| {
                json!({
                    "agent_id": a.agent_id,
                    "role": a.role,
                    "status": a.status,
                    "aborted": a.cancel.is_cancelled(),
                })
            })
            .collect();
        json!({
            "active": session.active && !session.terminated,
            "known": true,
            "terminated": session.terminated,
            "awaitingContinue": session.awaiting_continue,
            "swarm_id": session.swarm_id,
            "swarm_run_id": session.swarm_run_id,
            "agents": agents,
        })
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn observes_native_members(
        &self,
        owner: u64,
        key: &str,
        run: &str,
        agents: &[&str],
    ) -> bool {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (owner, key.to_owned());
        // A whole-run abort stops admission, but registered Workers still
        // own publication until their terminal outcomes commit.
        active.sessions.get(&key).is_some_and(|session| {
            session.swarm_run_id == run
                && active
                    .native_members
                    .get(&key)
                    .is_some_and(|members| agents.iter().all(|id| members.contains(*id)))
        })
    }

    pub fn status_owned(&self, owner_user_id: u64, key: &str) -> Option<Value> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let session = Self::find_owned_mut(&mut active.sessions, owner_user_id, key)?;
        Some(Self::project_status(session))
    }

    pub fn abort_owned(&self, owner_user_id: u64, key: &str) -> Option<Value> {
        let tokens: Vec<CancelToken> = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let session = Self::find_owned_mut(&mut active.sessions, owner_user_id, key)?;
            session.active = false;
            session.terminated = true;
            let mut list = vec![session.cancel.clone()];
            for agent in &mut session.agents {
                if agent.status == "running" || agent.status == "queued" {
                    agent.status = "stopped".to_owned();
                }
                list.push(agent.cancel.clone());
            }
            list
        };
        for token in tokens {
            token.cancel("swarm_abort");
        }
        Some(json!({"aborted": true}))
    }

    pub fn stop_agent_owned(
        &self,
        owner_user_id: u64,
        swarm_run_id: &str,
        agent_id: &str,
    ) -> Option<Value> {
        let action: Result<CancelToken, String> = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let mut owned = active.sessions.values_mut().filter(|session| {
                session.owner_user_id == owner_user_id
                    && session.swarm_run_id == swarm_run_id
                    && session.active
                    && !session.terminated
            });
            let session = owned.next()?;
            if owned.next().is_some() {
                return None;
            }
            let agent = session.agents.iter_mut().find(|a| a.agent_id == agent_id)?;
            if agent.status == "running" && !agent.cancel.is_cancelled() {
                agent.status = "stopped".to_owned();
                Ok(agent.cancel.clone())
            } else {
                Err(agent.status.clone())
            }
        };
        match action {
            Ok(cancel) => {
                cancel.cancel("swarm_agent_stop");
                Some(json!({"stopped": true, "status": "stopped"}))
            }
            Err(status) => Some(json!({
                "stopped": false,
                "reason": "not_running",
                "status": status,
            })),
        }
    }

    pub fn list_active_owned(&self, owner_user_id: u64) -> Vec<Value> {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<Value> = active
            .sessions
            .values()
            .filter(|s| s.owner_user_id == owner_user_id && s.active && !s.terminated)
            .map(|session| {
                let mut activity = Self::project_status(session);
                activity["swarm_key"] = json!(session.swarm_id);
                activity["swarm_id"] = json!(session.swarm_run_id);
                activity
            })
            .collect();
        rows.sort_by(|a, b| a["swarm_id"].as_str().cmp(&b["swarm_id"].as_str()));
        rows
    }

    pub fn cancel_all(&self, reason: &str) {
        let tokens: Vec<CancelToken> = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for session in active.sessions.values_mut() {
                session.active = false;
                session.terminated = true;
                out.push(session.cancel.clone());
                for agent in &mut session.agents {
                    out.push(agent.cancel.clone());
                }
            }
            out
        };
        for token in tokens {
            token.cancel(reason);
        }
    }
}
