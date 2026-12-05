//! Prepare and publish the exact checkpoint delta to the integration ref.
//! The caller records acceptance after verification and before publishing.

use super::checkpoint::{checked_oid, direct_revision, git, revision};
use super::{integration_gates, lane_err, project_identity};
use crate::error::{ProjectError, ProjectResult};
use crate::git_lanes_engine::{lanes_git, TempDirGuard};
use fs2::FileExt;
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use tofu_contracts::integration_execution::{CandidateIntent, JOB_KIND};

mod publication;
pub use publication::{update_integration_refs, IntegrationRefAction};

const CANDIDATE: &str = "refs/tofu/candidate";
const STABLE: &str = "refs/tofu/stable";

/// Keeps the same repository admission across preparation, verification and
/// publication, including across processes serving different owners.
pub struct CandidateTransaction {
    root: PathBuf,
    common: PathBuf,
    _lease: File,
    before: Option<String>,
    pub base: String,
}

pub enum CandidatePreparation {
    Clean {
        target: String,
        tree: String,
        paths: Vec<String>,
        retained_paths: Vec<String>,
    },
    Conflict {
        paths: Vec<String>,
    },
}

impl CandidateTransaction {
    pub fn open(project: &Path) -> ProjectResult<Self> {
        let (root, common) = project_identity(project)?;
        let metadata = common.join("tofu-integration");
        fs::create_dir_all(&metadata)
            .map_err(|error| lane_err(format!("Cannot open integration metadata: {error}")))?;
        let lease = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(metadata.join("candidate.lock"))
            .map_err(|error| {
                lane_err(format!("Cannot open integration repository lease: {error}"))
            })?;
        lease.try_lock_exclusive().map_err(|error| {
            ProjectError::workspace_busy(format!(
                "Integration repository lease unavailable: {error}"
            ))
        })?;
        let before = direct_revision(&root, CANDIDATE)?;
        let base = match &before {
            Some(candidate) => candidate.clone(),
            None => revision(&root, "HEAD")?.ok_or_else(|| lane_err("Project has no commits"))?,
        };
        checked_oid(&base)?;
        Ok(Self {
            root,
            common,
            _lease: lease,
            before,
            base,
        })
    }

    pub fn gate_command(&self) -> ProjectResult<Option<String>> {
        let mut gates = integration_gates(&self.root, &self.common)?;
        Ok(gates.remove("tofu.integrationtestcommand"))
    }

    pub fn project_root(&self) -> &Path {
        &self.root
    }

    pub fn check_changes(&self, target: &str) -> ProjectResult<()> {
        self.check_changes_from(&self.base, target)
    }

    pub fn check_changes_from(&self, base: &str, target: &str) -> ProjectResult<()> {
        checked_oid(base)?;
        checked_oid(target)?;
        let result = git(&self.root, &["diff", "--check", base, target, "--"], false)?;
        if result.code != 0 {
            return Err(lane_err(
                "The candidate failed Git's whitespace or conflict-marker checks",
            ));
        }
        Ok(())
    }

    /// Separate removed paths from written paths in one NUL-delimited Git
    /// inventory. A repair may remove an old prohibited object.
    pub fn change_inventory(
        &self,
        base: &str,
        target: &str,
    ) -> ProjectResult<(Vec<String>, Vec<String>)> {
        checked_oid(base)?;
        checked_oid(target)?;
        let diff = git(
            &self.root,
            &[
                "diff",
                "--name-status",
                "--no-renames",
                "-z",
                base,
                target,
                "--",
            ],
            true,
        )?;
        let mut fields = std::str::from_utf8(&diff.stdout)
            .map_err(|_| lane_err("Candidate changes contain a non-UTF-8 path"))?
            .split_terminator('\0');
        let mut paths = Vec::new();
        let mut retained = Vec::new();
        while let Some(status) = fields.next() {
            let path = fields
                .next()
                .filter(|path| !path.is_empty())
                .ok_or_else(|| lane_err("Git omitted a changed path"))?;
            if status != "D" {
                retained.push(path.to_owned());
            }
            paths.push(path.to_owned());
        }
        Ok((paths, retained))
    }

    fn write_candidate_commit(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
    ) -> ProjectResult<String> {
        checked_oid(tree)?;
        let identity = [
            ("GIT_AUTHOR_NAME", "Tofu Integration"),
            ("GIT_AUTHOR_EMAIL", "integration@tofu.local"),
            ("GIT_COMMITTER_NAME", "Tofu Integration"),
            ("GIT_COMMITTER_EMAIL", "integration@tofu.local"),
        ];
        let mut args = vec!["commit-tree", tree];
        for parent in parents {
            args.extend(["-p", checked_oid(parent)?]);
        }
        args.extend(["-m", message]);
        let target = lanes_git(
            &self.root,
            &args,
            &HashMap::new(),
            &identity,
            "",
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        checked_oid(&target)?;
        Ok(target)
    }

    /// Check in a disposable Git repository sharing read-only access to the
    /// source objects. It has no writer or canonical worktree registration.
    pub fn check_checkout(
        &self,
        target: &str,
        run: impl FnOnce(&Path) -> ProjectResult<()>,
    ) -> ProjectResult<()> {
        checked_oid(target)?;
        let scratch = TempDirGuard::new("integration-check-")?;
        let root = self
            .root
            .to_str()
            .ok_or_else(|| lane_err("Invalid project path"))?;
        let checkout = scratch.path().join("candidate");
        let path = checkout
            .to_str()
            .ok_or_else(|| lane_err("Invalid verification path"))?;
        git(
            scratch.path(),
            &[
                "clone",
                "--shared",
                "--no-checkout",
                "--no-tags",
                "--template=",
                "--",
                root,
                path,
            ],
            true,
        )?;
        git(&checkout, &["checkout", "--detach", target], true)?;
        run(&checkout)?;
        self.require_unchanged_checkout(&checkout, target)
    }

    pub fn require_unchanged_checkout(&self, checkout: &Path, target: &str) -> ProjectResult<()> {
        checked_oid(target)?;
        let entries = git(checkout, &["ls-files", "-v", "-z"], true)?;
        let hidden = entries
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|entry| entry.first())
            .any(|tag| *tag == b'S' || tag.is_ascii_lowercase());
        let diff = git(
            checkout,
            &[
                "-c",
                "core.fileMode=true",
                "diff",
                "--quiet",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD",
                "--",
            ],
            false,
        )?;
        if hidden || diff.code != 0 || revision(checkout, "HEAD")?.as_deref() != Some(target) {
            return Err(lane_err(
                "The project gate changed tracked candidate sources",
            ));
        }
        Ok(())
    }

    fn intent_reference(job: &str) -> ProjectResult<String> {
        let hex = job
            .strip_prefix(JOB_KIND)
            .and_then(|rest| rest.strip_prefix(':'))
            .filter(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| lane_err("Invalid integration job identity"))?;
        Ok(format!("refs/tofu/integration-intents/{hex}"))
    }

    /// Keep an unreachable candidate alive across a lost storage response or
    /// Git maintenance. The caller deletes only this exact pin after settlement.
    pub fn pin_intent(&self, job: &str, target: &str) -> ProjectResult<()> {
        checked_oid(target)?;
        let reference = Self::intent_reference(job)?;
        let previous =
            direct_revision(&self.root, &reference)?.unwrap_or_else(|| "0".repeat(target.len()));
        git(
            &self.root,
            &["update-ref", "--no-deref", &reference, target, &previous],
            true,
        )?;
        Ok(())
    }

    pub fn release_intent(&self, job: &str, target: &str) -> ProjectResult<()> {
        checked_oid(target)?;
        let reference = Self::intent_reference(job)?;
        if direct_revision(&self.root, &reference)?.as_deref() == Some(target) {
            git(
                &self.root,
                &["update-ref", "--no-deref", "-d", &reference, target],
                true,
            )?;
        }
        Ok(())
    }

    pub fn release_unbound_intent(&self, job: &str) -> ProjectResult<()> {
        let reference = Self::intent_reference(job)?;
        if let Some(target) = direct_revision(&self.root, &reference)? {
            self.release_intent(job, &target)?;
        }
        Ok(())
    }

    /// A restarted worker can settle a ref that already contains the exact
    /// accepted target. Otherwise only the frozen base can be advanced.
    pub fn apply_intent(&self, job: &str, intent: &CandidateIntent) -> ProjectResult<()> {
        checked_oid(&intent.base)?;
        checked_oid(&intent.target)?;
        checked_oid(&intent.tree)?;
        let tree = format!("{}^{{tree}}", intent.target);
        if revision(&self.root, &tree)?.as_deref() != Some(intent.tree.as_str()) {
            return Err(lane_err("Accepted candidate tree is missing"));
        }
        if let Some(current) = self.before.as_deref() {
            let ancestry = git(
                &self.root,
                &["merge-base", "--is-ancestor", &intent.target, current],
                false,
            )?;
            if ancestry.code == 0 {
                return Ok(());
            }
            if ancestry.code != 1 {
                return Err(lane_err("Cannot verify the published candidate ancestry"));
            }
        }
        let reference = Self::intent_reference(job)?;
        if self.base != intent.base
            || direct_revision(&self.root, &reference)?.as_deref() != Some(intent.target.as_str())
        {
            return Err(ProjectError::workspace_busy(
                "The prepared candidate requires reconciliation",
            ));
        }
        self.publish(&intent.target)
    }

    pub fn prepare(
        &self,
        workspace_base: &str,
        checkpoint: &str,
    ) -> ProjectResult<CandidatePreparation> {
        checked_oid(workspace_base)?;
        checked_oid(checkpoint)?;
        if git(
            &self.root,
            &["merge-base", "--is-ancestor", workspace_base, checkpoint],
            false,
        )?
        .code
            != 0
        {
            return Err(lane_err(
                "Checkpoint does not descend from its registered base",
            ));
        }
        let merged = git(
            &self.root,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                "--merge-base",
                workspace_base,
                &self.base,
                checkpoint,
            ],
            false,
        )?;
        if !matches!(merged.code, 0 | 1) {
            return Err(lane_err("Git could not prepare the integration candidate"));
        }
        let reply = std::str::from_utf8(&merged.stdout)
            .map_err(|_| lane_err("Candidate merge evidence is not UTF-8"))?;
        let mut fields = reply.split('\0');
        let tree = fields
            .next()
            .ok_or_else(|| lane_err("Candidate merge omitted its tree"))?
            .trim_end_matches('\n');
        checked_oid(tree)?;
        if merged.code == 1 {
            let paths = fields
                .take_while(|field| !field.is_empty())
                .map(str::to_owned)
                .collect();
            return Ok(CandidatePreparation::Conflict { paths });
        }
        let (paths, retained_paths) = self.change_inventory(&self.base, tree)?;
        let target = if paths.is_empty() {
            self.base.clone()
        } else {
            self.write_candidate_commit(
                tree,
                &[&self.base],
                &format!("Integrate checkpoint {checkpoint}"),
            )?
        };
        Ok(CandidatePreparation::Clean {
            target,
            tree: tree.to_owned(),
            paths,
            retained_paths,
        })
    }

    fn publish(&self, target: &str) -> ProjectResult<()> {
        checked_oid(target)?;
        if self.before.is_none()
            && revision(&self.root, "HEAD")?.as_deref() != Some(self.base.as_str())
        {
            return Err(ProjectError::workspace_busy(
                "Canonical HEAD changed before the first candidate publication",
            ));
        }
        if target != self.base {
            let parent = format!("{target}^1");
            if revision(&self.root, &parent)?.as_deref() != Some(self.base.as_str()) {
                return Err(lane_err(
                    "Verified candidate does not extend its captured base",
                ));
            }
        }
        let mut commands = match self.before.as_deref() {
            Some(before) => format!("option no-deref\nupdate {CANDIDATE} {target} {before}\n"),
            None => format!(
                "verify HEAD {}\noption no-deref\ncreate {CANDIDATE} {target}\n",
                self.base
            ),
        };
        if self.before.is_none() && direct_revision(&self.root, STABLE)?.is_none() {
            commands.push_str(&format!("option no-deref\ncreate {STABLE} {}\n", self.base));
        }
        lanes_git(
            &self.root,
            &["update-ref", "--create-reflog", "--stdin"],
            &HashMap::new(),
            &[],
            "",
            Some(commands.as_bytes()),
            true,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_lanes_engine::TempDirGuard;

    #[test]
    fn integrates_only_the_delta_from_the_registered_base() {
        let fixture = TempDirGuard::new("integration-candidate-").unwrap();
        let root = fixture.path();
        let command = |args: &[&str]| {
            git(root, args, true)
                .unwrap()
                .stdout_str()
                .trim()
                .to_owned()
        };
        let commit = |message| {
            command(&[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ])
        };
        command(&["init", "-b", "main"]);
        commit("Common history");
        let previous_candidate = command(&["rev-parse", "HEAD"]);
        command(&["symbolic-ref", CANDIDATE, "refs/heads/main"]);
        assert!(CandidateTransaction::open(root).is_err());
        command(&["symbolic-ref", "--delete", CANDIDATE]);
        command(&["update-ref", CANDIDATE, &previous_candidate]);
        fs::write(
            root.join("base-only.txt"),
            "This belongs to the writer's baseline",
        )
        .unwrap();
        command(&["add", "--", "base-only.txt"]);
        commit("Create a newer writer base");
        let base = command(&["rev-parse", "HEAD"]);
        fs::write(root.join("delivered.txt"), "This is the writer change").unwrap();
        command(&["add", "--", "delivered.txt"]);
        commit("Checkpoint the writer change");
        let checkpoint = command(&["rev-parse", "HEAD"]);
        let transaction = CandidateTransaction::open(root).unwrap();
        assert!(matches!(
            CandidateTransaction::open(root),
            Err(ProjectError::WorkspaceBusy(_))
        ));
        let CandidatePreparation::Clean { target, paths, .. } =
            transaction.prepare(&base, &checkpoint).unwrap()
        else {
            panic!("independent change should apply cleanly")
        };
        assert_eq!(paths, ["delivered.txt"]);
        assert_eq!(
            command(&["ls-tree", "--name-only", &target]),
            "delivered.txt"
        );
        assert_eq!(command(&["rev-parse", CANDIDATE]), previous_candidate);
        transaction.publish(&target).unwrap();
        assert_eq!(command(&["rev-parse", CANDIDATE]), target);
        assert_eq!(command(&["rev-parse", "HEAD"]), checkpoint);
    }
}
