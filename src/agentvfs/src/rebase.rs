//! Linear, filesystem-only rebase with durable per-commit conflict progress.

use std::io;

use crate::commit::Commit;
use crate::error::CasError;
use crate::hash::{Hash, ZERO_HASH};
use crate::merge::{MergeKind, MergeTreeOutcome};
use crate::merge_state::{MergePlan, MergePlanStatus};
use crate::rebase_state::{rebase_plan_id, RebasePlan};
use crate::repository::{map_cas, Repository};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RebaseCompletion {
    pub root: Hash,
    pub head: Hash,
    pub original_head: Hash,
    pub replayed: usize,
}

#[derive(Clone, Debug)]
pub enum RebaseOutcome {
    Completed(RebaseCompletion),
    Planned(Box<RebasePlan>),
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("agentvfs: {}", message.into()))
}

fn would_block(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, format!("agentvfs: {}", message.into()))
}

struct RebaseStep<'a> {
    branch: &'a str,
    original_head: Hash,
    onto: Hash,
    new_head: Hash,
    commits: Vec<Hash>,
    replayed: usize,
    total: usize,
}

fn build_step(repo: &Repository, step: RebaseStep<'_>) -> io::Result<RebasePlan> {
    let RebaseStep {
        branch,
        original_head,
        onto,
        new_head,
        commits,
        replayed,
        total,
    } = step;
    let current = *commits.first().ok_or_else(|| invalid("rebase step has no source commit"))?;
    let original = repo.store().read_commit(&current).map_err(map_cas)?;
    let [parent] = original.parents.as_slice() else {
        return Err(invalid("rebase accepts only direct single-parent chains"));
    };
    let run = crate::merge::three_way_merge_ctx(
        repo.store(),
        parent,
        &new_head,
        &current,
        &repo.merge_context(),
    )
    .map_err(map_cas)?;
    let (tree, conflicts) = match run.outcome {
        MergeTreeOutcome::Merged(tree) => {
            crate::working_tree::ensure_working_tree_identities(repo.store(), &tree).map_err(map_cas)?;
            (Some(crate::merge_state::serialize_merge_tree(&tree, repo.store()).map_err(map_cas)?), Vec::new())
        }
        MergeTreeOutcome::Conflicts(conflicts) => (None, conflicts),
    };
    let status = if conflicts.is_empty() {
        MergePlanStatus::Ready
    } else {
        MergePlanStatus::Open
    };
    let mut plan = RebasePlan {
        id: ZERO_HASH,
        merge: MergePlan {
            id: ZERO_HASH,
            target_branch: branch.to_string(),
            base: *parent,
            ours: new_head,
            theirs: current,
            kind: MergeKind::Merge,
            tree,
            prepared_commit: None,
            status,
            conflicts,
        },
        branch: branch.to_string(),
        original_head,
        onto,
        remaining: commits[1..].to_vec(),
        replayed,
        total,
        prepared_commit: None,
    };
    plan.id = rebase_plan_id(&plan).map_err(map_cas)?;
    plan.merge.id = plan.id;
    if let Ok(existing) = repo.store().read_rebase_plan(&plan.id) {
        return Ok(existing.plan);
    }
    repo.store().write_rebase_plan(&plan).map_err(map_cas)?;
    Ok(plan)
}

impl Repository {
    pub fn rebase_start(&self, branch: &str, onto: Hash, expected_old: Hash) -> io::Result<RebaseOutcome> {
        let _control = self.lock();
        let current = self.store().read_ref(branch).map_err(map_cas)?;
        if current != Some(expected_old) {
            return Err(would_block(format!(
                "rebase expected branch '{branch}' at {expected_old}, found {current:?}"
            )));
        }
        self.store().read_commit(&onto).map_err(map_cas)?;
        let head_commit = self.store().read_commit(&expected_old).map_err(map_cas)?;
        if crate::merge::is_ancestor(self.store(), &onto, &expected_old).map_err(map_cas)? {
            return Ok(RebaseOutcome::Completed(RebaseCompletion {
                root: head_commit.tree,
                head: expected_old,
                original_head: expected_old,
                replayed: 0,
            }));
        }
        if crate::merge::is_ancestor(self.store(), &expected_old, &onto).map_err(map_cas)? {
            crate::retention::retain_ref_history(self.store(), branch, Some(expected_old)).map_err(map_cas)?;
            if !self
                .store()
                .compare_and_swap_ref(branch, Some(expected_old), &onto)
                .map_err(map_cas)?
            {
                return Err(would_block(format!("branch '{branch}' changed during rebase")));
            }
            let root = self.store().read_commit(&onto).map_err(map_cas)?.tree;
            return Ok(RebaseOutcome::Completed(RebaseCompletion {
                root,
                head: onto,
                original_head: expected_old,
                replayed: 0,
            }));
        }
        let base = crate::merge::merge_base(self.store(), &expected_old, &onto)
            .map_err(map_cas)?
            .ok_or_else(|| invalid("rebase requires a common ancestor"))?;
        let mut commits = Vec::new();
        let mut cursor = expected_old;
        while cursor != base {
            let commit = self.store().read_commit(&cursor).map_err(map_cas)?;
            if commit.parents.len() != 1 {
                return Err(invalid("rebase accepts only direct single-parent chains"));
            }
            if commit.runtime_snapshot_ref.is_some() {
                return Err(invalid("rebase does not rewrite runtime-snapshot-linked commits"));
            }
            commits.push(cursor);
            cursor = commit.parents[0];
        }
        commits.reverse();
        let total = commits.len();
        build_step(
            self,
            RebaseStep {
                branch,
                original_head: expected_old,
                onto,
                new_head: onto,
                commits,
                replayed: 0,
                total,
            },
        )
        .map(|plan| RebaseOutcome::Planned(Box::new(plan)))
    }

    pub fn rebase_status(&self, id: &Hash) -> io::Result<RebasePlan> {
        let _control = self.lock();
        Ok(self.store().read_rebase_plan(id).map_err(map_cas)?.plan)
    }

    pub fn rebase_continue(&self, id: &Hash) -> io::Result<RebaseOutcome> {
        let _control = self.lock();
        let stored = self.store().read_rebase_plan(id).map_err(map_cas)?;
        let mut plan = stored.plan;
        if plan.unresolved() {
            return Err(would_block("rebase has unresolved conflicts"));
        }
        let root = plan.merge.tree.ok_or_else(|| invalid("rebase step is ready but has no tree"))?;
        let original = self.store().read_commit(&plan.merge.theirs).map_err(map_cas)?;
        let commit = if let Some(prepared) = plan.prepared_commit {
            let commit = self.store().read_commit(&prepared).map_err(map_cas)?;
            if commit.tree != root || commit.parents != vec![plan.merge.ours] {
                return Err(invalid("prepared rebase commit does not match its plan"));
            }
            prepared
        } else {
            let mut rebased = Commit::new(root, vec![plan.merge.ours], original.timestamp_ns);
            rebased.session_id = original.session_id;
            rebased.label = original.label;
            rebased.policy_version = original.policy_version;
            rebased.agent_id = original.agent_id;
            rebased.task_id = original.task_id;
            rebased.agent_state_ref = original.agent_state_ref;
            rebased.runtime_snapshot_ref = None;
            rebased.turn_id = original.turn_id;
            rebased.tool_call_id = original.tool_call_id;
            let prepared = self.store().write_commit(&rebased).map_err(map_cas)?;
            plan.prepared_commit = Some(prepared);
            self.store().write_rebase_plan(&plan).map_err(map_cas)?;
            prepared
        };

        if !plan.remaining.is_empty() {
            let remaining = plan.remaining.clone();
            let next = remaining[0];
            let next_parent = self.store().read_commit(&next).map_err(map_cas)?.parents[0];
            if next_parent != plan.merge.theirs {
                return Err(invalid("rebase source chain is not linear"));
            }
            let next_plan = build_step(
                self,
                RebaseStep {
                    branch: &plan.branch,
                    original_head: plan.original_head,
                    onto: plan.onto,
                    new_head: commit,
                    commits: remaining,
                    replayed: plan.replayed + 1,
                    total: plan.total,
                },
            )?;
            self.store().delete_rebase_plan(id).map_err(map_cas)?;
            return Ok(RebaseOutcome::Planned(Box::new(next_plan)));
        }

        let current = self.store().read_ref(&plan.branch).map_err(map_cas)?;
        if current != Some(commit) {
            if current != Some(plan.original_head) {
                return Err(would_block(format!(
                    "rebase target branch '{}' advanced; the original head was not overwritten",
                    plan.branch
                )));
            }
            crate::retention::retain_ref_history(self.store(), &plan.branch, Some(plan.original_head))
                .map_err(map_cas)?;
            if !self
                .store()
                .compare_and_swap_ref(&plan.branch, Some(plan.original_head), &commit)
                .map_err(map_cas)?
            {
                return Err(would_block(format!("branch '{}' changed during rebase", plan.branch)));
            }
        }
        self.store().delete_rebase_plan(id).map_err(map_cas)?;
        Ok(RebaseOutcome::Completed(RebaseCompletion {
            root,
            head: commit,
            original_head: plan.original_head,
            replayed: plan.replayed + 1,
        }))
    }

    pub fn rebase_abort(&self, id: &Hash) -> io::Result<bool> {
        let _control = self.lock();
        self.store().delete_rebase_plan(id).map_err(map_cas)
    }

    pub(crate) fn read_rebase_if_present(&self, id: &Hash) -> io::Result<Option<RebasePlan>> {
        match self.store().read_rebase_plan(id) {
            Ok(stored) => Ok(Some(stored.plan)),
            Err(CasError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(map_cas(error)),
        }
    }
}
