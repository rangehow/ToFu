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

/// Live execution metadata for one subagent inside an active swarm session.
#[derive(Clone, Default)]
pub struct SwarmAgentProgress {
    pub project_path: Option<String>,
    pub workspace: Option<String>,
    pub branch: Option<String>,
    pub rounds_used: u32,
    pub last_tool: Option<String>,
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
    // Per-member live execution telemetry keyed by `(owner_user_id, swarm_id, agent_id)`.
    member_progress: HashMap<(u64, String, String), SwarmAgentProgress>,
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
        active
            .member_progress
            .retain(|(owner, swarm, _), _| !(*owner == key.0 && swarm == &key.1));
        active.sessions.insert(key, session);
    }

    /// Register a resident-hosted Swarm session whose members are owned by this
    /// process and emit `background_poll_events.swarm_changed` wakeups on
    /// transition/settlement.
    pub fn register_admitted_session(&self, session: SwarmSessionState) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (session.owner_user_id, session.swarm_id.clone());
        let members: std::collections::BTreeSet<String> = session
            .agents
            .iter()
            .map(|agent| agent.agent_id.clone())
            .collect();
        active
            .member_progress
            .retain(|(owner, swarm, _), _| !(*owner == key.0 && swarm == &key.1));
        active.native_members.insert(key.clone(), members);
        active.sessions.insert(key, session);
    }

    /// Update live status and execution telemetry for a member of an active run.
    #[allow(clippy::too_many_arguments)]
    pub fn update_member_progress(
        &self,
        owner_user_id: u64,
        swarm_id: &str,
        run: &str,
        agent_id: &str,
        status: Option<&str>,
        project_path: Option<&str>,
        workspace: Option<&str>,
        branch: Option<&str>,
        rounds_used: Option<u32>,
        last_tool: Option<&str>,
    ) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (owner_user_id, swarm_id.to_owned());
        let Some(session) = active
            .sessions
            .get_mut(&key)
            .filter(|s| s.swarm_run_id == run)
        else {
            return;
        };
        if let Some(next_status) = status {
            if let Some(agent) = session.agents.iter_mut().find(|a| a.agent_id == agent_id) {
                if !matches!(
                    agent.status.as_str(),
                    "stopped" | "cancelled" | "completed" | "failed"
                ) {
                    agent.status = next_status.to_owned();
                }
            }
        }
        let prog = active
            .member_progress
            .entry((owner_user_id, swarm_id.to_owned(), agent_id.to_owned()))
            .or_default();
        if let Some(p) = project_path {
            prog.project_path = Some(p.to_owned());
        }
        if let Some(w) = workspace {
            prog.workspace = Some(w.to_owned());
        }
        if let Some(b) = branch {
            prog.branch = Some(b.to_owned());
        }
        if let Some(r) = rounds_used {
            prog.rounds_used = r;
        }
        if let Some(t) = last_tool {
            prog.last_tool = Some(t.to_owned());
        }
    }

    /// Return all active `(swarm_id, swarm_run_id)` pairs owned by `owner_user_id`
    /// that match `alias` (e.g. a conversation ID) or `swarm_id`.
    pub fn active_sessions_for_alias(
        &self,
        owner_user_id: u64,
        alias: &str,
    ) -> Vec<(String, String)> {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut out: Vec<(String, String)> = active
            .sessions
            .values()
            .filter(|s| {
                s.owner_user_id == owner_user_id
                    && s.active
                    && !s.terminated
                    && (s.swarm_id == alias
                        || s.swarm_run_id == alias
                        || s.task_aliases.iter().any(|a| a == alias))
            })
            .map(|s| (s.swarm_id.clone(), s.swarm_run_id.clone()))
            .collect();
        out.sort();
        out
    }

    /// Check whether a specific `swarm_id` currently has an active (non-terminated)
    /// session hosted in this process.
    pub fn is_swarm_active(&self, owner_user_id: u64, swarm_id: &str) -> bool {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        active
            .sessions
            .get(&(owner_user_id, swarm_id.to_owned()))
            .is_some_and(|s| s.active && !s.terminated)
    }

    /// Cancel an agent across any pending/queued/running state (used by
    /// `manage_agents(action="stop")` when stopping queued/dependent agents too).
    pub fn stop_member_any_state(
        &self,
        owner_user_id: u64,
        swarm_key_or_run: &str,
        agent_id: &str,
    ) -> Option<Value> {
        let action: Result<CancelToken, String> = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let session = active.sessions.values_mut().find(|session| {
                session.owner_user_id == owner_user_id
                    && session.active
                    && !session.terminated
                    && (session.swarm_run_id == swarm_key_or_run
                        || session.swarm_id == swarm_key_or_run
                        || session.task_aliases.iter().any(|a| a == swarm_key_or_run))
                    && session.agents.iter().any(|a| a.agent_id == agent_id)
            })?;
            let agent = session.agents.iter_mut().find(|a| a.agent_id == agent_id)?;
            if matches!(agent.status.as_str(), "pending" | "queued" | "running")
                && !agent.cancel.is_cancelled()
            {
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
        active
            .member_progress
            .retain(|(owner, swarm, _), _| !(*owner == key.0 && swarm == &key.1));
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
            active
                .member_progress
                .retain(|(owner, swarm, _), _| !(*owner == key.0 && swarm == &key.1));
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
        // Match `swarm_run_id` / `task_aliases` with the same termination
        // semantics as `swarm_id`: prefer a unique active match when present,
        // and fall back to a unique terminated match so terminated sessions
        // remain consistently inspectable by run ID or alias.
        let mut active_key: Option<(u64, String)> = None;
        let mut active_count = 0usize;
        let mut any_key: Option<(u64, String)> = None;
        let mut any_count = 0usize;
        for (map_key, session) in map.iter() {
            if session.owner_user_id != owner_user_id {
                continue;
            }
            if session.swarm_run_id == key || session.task_aliases.iter().any(|alias| alias == key)
            {
                any_count += 1;
                any_key = Some(map_key.clone());
                if !session.terminated {
                    active_count += 1;
                    active_key = Some(map_key.clone());
                }
            }
        }
        let chosen = if active_count == 1 {
            active_key
        } else if active_count == 0 && any_count == 1 {
            any_key
        } else {
            None
        }?;
        map.get_mut(&chosen)
    }

    fn project_status(
        session: &SwarmSessionState,
        progress: &HashMap<(u64, String, String), SwarmAgentProgress>,
    ) -> Value {
        let agents: Vec<Value> = session
            .agents
            .iter()
            .map(|a| {
                let mut item = json!({
                    "agent_id": a.agent_id,
                    "role": a.role,
                    "status": a.status,
                    "aborted": a.cancel.is_cancelled(),
                });
                if let Some(prog) = progress.get(&(
                    session.owner_user_id,
                    session.swarm_id.clone(),
                    a.agent_id.clone(),
                )) {
                    if let Some(ref p) = prog.project_path {
                        item["project_path"] = json!(p);
                    }
                    if let Some(ref w) = prog.workspace {
                        item["workspace"] = json!(w);
                    }
                    if let Some(ref b) = prog.branch {
                        item["branch"] = json!(b);
                    }
                    if prog.rounds_used > 0 {
                        item["rounds_used"] = json!(prog.rounds_used);
                    }
                    if let Some(ref t) = prog.last_tool {
                        item["last_tool"] = json!(t);
                    }
                }
                item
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
        let LiveSwarmSessions {
            sessions,
            member_progress,
            ..
        } = &mut *active;
        let session = Self::find_owned_mut(sessions, owner_user_id, key)?;
        Some(Self::project_status(session, member_progress))
    }

    pub fn abort_owned(&self, owner_user_id: u64, key: &str) -> Option<Value> {
        let tokens: Vec<CancelToken> = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let session = Self::find_owned_mut(&mut active.sessions, owner_user_id, key)?;
            session.active = false;
            session.terminated = true;
            let mut list = vec![session.cancel.clone()];
            for agent in &mut session.agents {
                if matches!(agent.status.as_str(), "running" | "queued" | "pending") {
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
                let mut activity = Self::project_status(session, &active.member_progress);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_owned_mut_matches_terminated_session_consistently_by_run_id_and_alias() {
        let reg = SwarmSessionRegistry::new();
        reg.register(SwarmSessionState {
            owner_user_id: 7,
            swarm_id: "swarm-1".into(),
            swarm_run_id: "run-1".into(),
            active: true,
            task_aliases: vec!["alias-task-1".into()],
            terminated: false,
            awaiting_continue: false,
            cancel: CancelToken::new(),
            agents: Vec::new(),
        });
        assert!(reg.abort_owned(7, "swarm-1").is_some());
        let by_id = reg.status_owned(7, "swarm-1").unwrap();
        let by_run = reg
            .status_owned(7, "run-1")
            .expect("terminated session must remain visible by swarm_run_id");
        let by_alias = reg
            .status_owned(7, "alias-task-1")
            .expect("terminated session must remain visible by task_alias");
        assert_eq!(by_id["terminated"], true);
        assert_eq!(by_run["terminated"], true);
        assert_eq!(by_alias["terminated"], true);
        assert_eq!(by_id["swarm_id"], by_run["swarm_id"]);
        assert_eq!(by_id["swarm_id"], by_alias["swarm_id"]);
    }
}
