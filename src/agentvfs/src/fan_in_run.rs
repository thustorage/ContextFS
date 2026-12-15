use std::collections::BTreeSet;
use std::io;

use crate::commit::COMMIT_TAG;
use crate::error::CasError;
use crate::fan_in::{
    FanInConflictPolicy, FanInReport, FanInReportStatus, FanInStep, FanInStepStatus,
    StoredFanInReport,
};
use crate::hash::Hash;
use crate::merge::MergeKind;
use crate::merge_state::MergePlan;
use crate::repository::{map_cas, FanInRequest, Repository};

const MAX_PLAN_ATTEMPTS: usize = 4;

fn read_report(
    repo: &Repository,
    operation_id: &str,
) -> io::Result<Option<StoredFanInReport>> {
    match repo.store().read_fan_in_report(operation_id) {
        Ok(stored) => Ok(Some(stored)),
        Err(CasError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(map_cas(error)),
    }
}

fn write_report_control_held(
    repo: &Repository,
    report: &FanInReport,
    durable: Option<&StoredFanInReport>,
) -> io::Result<StoredFanInReport> {
    repo.store()
        .write_fan_in_report_from(report, durable)
        .map_err(map_cas)
}

/// Publish without a durable-state hint: the store reloads the journal chain
/// to compute the delta. Correct anywhere; the step engine passes its own
/// state through `ReportWriter` to skip that reload.
///
/// The shared gate is enough: a report's pointer belongs to one operation
/// (the `fan_in_operations` lock serializes its writers, and the store's
/// per-operation pointer lock serializes the read → append → repoint
/// sequence across instances and processes), every record is durable before
/// the pointer's atomic rename, and `fan_in_forget` — the only thing that
/// removes a pointer — takes the exclusive gate.
fn write_report(repo: &Repository, report: &FanInReport) -> io::Result<StoredFanInReport> {
    let _gate = repo.lock_shared();
    write_report_control_held(repo, report, None)
}

/// Durable-report writer for one fan-in operation. The store diffs directly
/// against this durable state: unchanged reports append nothing, and updates
/// avoid serializing and hashing the full report merely to detect a no-op.
struct ReportWriter<'a> {
    repo: &'a Repository,
    durable: Option<StoredFanInReport>,
}

impl<'a> ReportWriter<'a> {
    fn seeded(repo: &'a Repository, durable: Option<StoredFanInReport>) -> Self {
        Self { repo, durable }
    }

    fn write(&mut self, report: &FanInReport) -> io::Result<()> {
        if let Some(durable) = &self.durable {
            if !crate::fan_in::fan_in_report_changed(report, &durable.report).map_err(map_cas)? {
                return Ok(());
            }
        }
        let _gate = self.repo.lock_shared();
        let stored = write_report_control_held(self.repo, report, self.durable.as_ref())?;
        self.durable = Some(stored);
        Ok(())
    }
}

/// A plan is one immutable, id-addressed object: nothing below moves a ref,
/// so storing it shares the commit gate.
fn write_merge_plan(repo: &Repository, plan: &MergePlan) -> io::Result<()> {
    let _gate = repo.lock_shared();
    repo.store().write_merge_plan(plan).map_err(map_cas)?;
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn target_head(repo: &Repository, target: &str) -> io::Result<Hash> {
    repo.store()
        .read_ref(target)
        .map_err(map_cas)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("agentvfs: target branch '{target}' has no head"),
            )
        })
}

fn create_report(
    repo: &Repository,
    request: &FanInRequest,
) -> io::Result<StoredFanInReport> {
    crate::fan_in::fan_in_operation_key(&request.operation_id).map_err(map_cas)?;
    if request.sources.is_empty() {
        return Err(invalid("agentvfs: fan-in requires at least one source"));
    }
    let mut unique = BTreeSet::new();
    for source in &request.sources {
        if source == &request.target_branch {
            return Err(invalid("agentvfs: cannot merge a branch into itself"));
        }
        if !unique.insert(source) {
            return Err(invalid(format!(
                "agentvfs: duplicate fan-in source '{source}'"
            )));
        }
    }
    repo.assert_branch_clean(&request.target_branch)?;
    let _gate = repo.lock_shared();
    let initial_head = target_head(repo, &request.target_branch)?;
    let mut steps = Vec::with_capacity(request.sources.len());
    for source in &request.sources {
        let source_commit = repo
            .store()
            .read_ref(source)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: source branch '{source}' has no head"),
                )
            })?;
        if repo
            .store()
            .object_tag(&source_commit)
            .map_err(map_cas)?
            .as_slice()
            != COMMIT_TAG
        {
            return Err(invalid(format!(
                "agentvfs: fan-in source '{source}' must name a commit"
            )));
        }
        steps.push(FanInStep {
            source: source.clone(),
            source_commit,
            status: FanInStepStatus::Pending,
        });
    }
    let report = FanInReport {
        operation_id: request.operation_id.clone(),
        target_branch: request.target_branch.clone(),
        initial_head,
        final_head: initial_head,
        conflict_policy: request.conflict_policy,
        provenance: request.provenance.clone(),
        steps,
        status: FanInReportStatus::Running,
    };
    let stored = write_report_control_held(repo, &report, None)?;
    Ok(stored)
}

fn request_matches(report: &FanInReport, request: &FanInRequest) -> bool {
    report.target_branch == request.target_branch
        && report.conflict_policy == request.conflict_policy
        && report.provenance == request.provenance
        && report
            .steps
            .iter()
            .map(|step| step.source.as_str())
            .eq(request.sources.iter().map(String::as_str))
}

/// The commit this plan already published, if the target head's ancestry
/// holds it. A pure read, so it shares the commit gate: a fan-in step no
/// longer parks other workspaces behind its ancestry walk.
fn find_publication(
    repo: &Repository,
    plan: &MergePlan,
    target_head: Hash,
) -> io::Result<Option<Hash>> {
    let _gate = repo.lock_shared();
    if repo
        .store()
        .object_tag(&target_head)
        .map_err(map_cas)?
        .as_slice()
        != COMMIT_TAG
    {
        return Ok(None);
    }
    let mut stack = vec![target_head];
    let mut seen = BTreeSet::new();
    let mut best = None;
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) {
            continue;
        }
        let commit = repo.store().read_commit(&hash).map_err(map_cas)?;
        let matched = match plan.kind {
            MergeKind::UpToDate => hash == plan.ours,
            MergeKind::FastForward => hash == plan.theirs,
            MergeKind::Merge => {
                commit.parents == vec![plan.ours, plan.theirs]
                    && plan.tree.is_none_or(|tree| tree == commit.tree)
            }
        };
        if matched {
            best = Some(best.map_or(hash, |current: Hash| current.min(hash)));
        }
        // What a plan publishes sits at or above BOTH of its parents: a Merge
        // commit has `ours` and `theirs` as parents, and a FastForward /
        // UpToDate match is `theirs` / `ours` itself. So the walk stops at
        // either instead of reading the whole history on every step — a
        // divergent `theirs` must not walk down its own ancestry either.
        if hash == plan.ours || hash == plan.theirs {
            continue;
        }
        stack.extend(commit.parents);
    }
    Ok(best)
}

fn finish_step(
    repo: &Repository,
    writer: &mut ReportWriter<'_>,
    report: &mut FanInReport,
    index: usize,
    commit: Hash,
    kind: MergeKind,
) -> io::Result<()> {
    report.steps[index].status = FanInStepStatus::Integrated { commit, kind };
    report.final_head = target_head(repo, &report.target_branch)?;
    writer.write(report)
}

fn blocked(
    repo: &Repository,
    writer: &mut ReportWriter<'_>,
    report: &mut FanInReport,
    index: usize,
) -> io::Result<FanInReport> {
    report.steps[index].status = FanInStepStatus::Pending;
    report.status = FanInReportStatus::Blocked;
    report.final_head = target_head(repo, &report.target_branch)?;
    writer.write(report)?;
    Ok(report.clone())
}

/// Outcome of resuming one conflicted step under continue semantics.
enum ResumedConflict {
    /// The plan's durable copy exists: drive it (the stored plan is
    /// authoritative — resolutions land in the store, not the report).
    Drive,
    /// Recovery completed the step: adopt the publication, move on.
    NextStep,
    /// Recovery reset the step to Pending: rebuild from the pinned source.
    Rebuild,
}

/// A conflicted step resumes from its durable plan. If the plan pointer is
/// gone it was either published and removed elsewhere (adopt that commit via
/// `find_publication`) or removed without publishing (reset to Pending and
/// rebuild from the pinned source commit — a missing plan never fabricates a
/// publication).
fn resume_conflicted(
    repo: &Repository,
    writer: &mut ReportWriter<'_>,
    report: &mut FanInReport,
    index: usize,
    plan: &MergePlan,
) -> io::Result<ResumedConflict> {
    match repo.store().read_merge_plan(&plan.id) {
        Ok(_) => Ok(ResumedConflict::Drive),
        Err(CasError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            let current = match target_head(repo, &report.target_branch) {
                Ok(head) => Some(head),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            if let Some(head) = current {
                if let Some(commit) = find_publication(repo, plan, head)? {
                    report.steps[index].status = FanInStepStatus::Integrated {
                        commit,
                        kind: plan.kind,
                    };
                    report.final_head = head;
                    writer.write(report)?;
                    return Ok(ResumedConflict::NextStep);
                }
            }
            report.steps[index].status = FanInStepStatus::Pending;
            writer.write(report)?;
            Ok(ResumedConflict::Rebuild)
        }
        Err(error) => Err(map_cas(error)),
    }
}

/// Replace a stale, fully resolved conflict plan via `merge_replan`, which
/// keeps resolutions whose conflict inputs are unchanged. Report-first: the
/// replacement is persisted in the step report before the old plan is
/// aborted, so a crash between the two can never lose the carried
/// resolutions — the next resume replans to the very same plan id and moves
/// on. Returns true when the replacement still waits on resolutions (a
/// changed conflict dropped its resolution).
fn replan_resolved(
    repo: &Repository,
    writer: &mut ReportWriter<'_>,
    report: &mut FanInReport,
    index: usize,
    plan: &MergePlan,
) -> io::Result<bool> {
    let replanned = repo.merge_replan(&plan.id)?;
    report.steps[index].status = if replanned.unresolved() {
        FanInStepStatus::Conflicted {
            plan: replanned.clone(),
        }
    } else {
        FanInStepStatus::Planned {
            plan: replanned.clone(),
        }
    };
    writer.write(report)?;
    if replanned.id != plan.id {
        repo.merge_abort(&plan.id)?;
    }
    Ok(replanned.unresolved())
}

/// Retry exhaustion for a plan that carries resolutions: the plan stays
/// durable and the step stays Conflicted so a later continue can publish it.
/// The plain Blocked path resets the step to Pending, which would drop them.
fn blocked_with_plan(
    repo: &Repository,
    writer: &mut ReportWriter<'_>,
    report: &mut FanInReport,
    index: usize,
    plan: &MergePlan,
) -> io::Result<FanInReport> {
    report.steps[index].status = FanInStepStatus::Conflicted { plan: plan.clone() };
    report.status = FanInReportStatus::Blocked;
    report.final_head = target_head(repo, &report.target_branch)?;
    writer.write(report)?;
    Ok(report.clone())
}

/// Shared transition after a stale plan or publication CAS miss during resume.
enum ResumePlanAction {
    Retry,
    NextStep,
    Return,
}

fn replan_resolved_after_miss(
    repo: &Repository,
    writer: &mut ReportWriter<'_>,
    report: &mut FanInReport,
    index: usize,
    plan: &MergePlan,
    attempts: &mut usize,
) -> io::Result<ResumePlanAction> {
    *attempts += 1;
    if *attempts >= MAX_PLAN_ATTEMPTS {
        blocked_with_plan(repo, writer, report, index, plan)?;
        return Ok(ResumePlanAction::Return);
    }
    if !replan_resolved(repo, writer, report, index, plan)? {
        return Ok(ResumePlanAction::Retry);
    }
    if report.conflict_policy == FanInConflictPolicy::Stop {
        report.status = FanInReportStatus::Conflicted;
        report.final_head = target_head(repo, &report.target_branch)?;
        writer.write(report)?;
        return Ok(ResumePlanAction::Return);
    }
    Ok(ResumePlanAction::NextStep)
}

fn repair_terminal_plans(
    repo: &Repository,
    writer: &mut ReportWriter<'_>,
    report: &mut FanInReport,
) -> io::Result<()> {
    for index in 0..report.steps.len() {
        let FanInStepStatus::Conflicted { plan } = &report.steps[index].status else {
            continue;
        };
        let plan = plan.clone();
        match repo.store().read_merge_plan(&plan.id) {
            Ok(_) => {}
            Err(CasError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                if let Ok(current) = target_head(repo, &report.target_branch) {
                    if let Some(commit) = find_publication(repo, &plan, current)? {
                        report.steps[index].status = FanInStepStatus::Integrated {
                            commit,
                            kind: plan.kind,
                        };
                        report.final_head = current;
                        writer.write(report)?;
                        continue;
                    }
                }
                write_merge_plan(repo, &plan)?;
            }
            Err(error) => return Err(map_cas(error)),
        }
    }
    Ok(())
}

pub(crate) fn run(repo: &Repository, request: &FanInRequest) -> io::Result<FanInReport> {
    let stored = match read_report(repo, &request.operation_id)? {
        Some(stored) => {
            if !request_matches(&stored.report, request) {
                return Err(invalid(format!(
                    "agentvfs: fan-in operation '{}' already names a different request",
                    request.operation_id
                )));
            }
            stored
        }
        None => create_report(repo, request)?,
    };
    let mut report = stored.report.clone();
    let mut writer = ReportWriter::seeded(repo, Some(stored));
    if report.status != FanInReportStatus::Running && report.status != FanInReportStatus::Blocked {
        repair_terminal_plans(repo, &mut writer, &mut report)?;
        return Ok(report);
    }
    drive_steps(repo, &mut writer, report, false)
}

/// Resume a stored operation: Running, Blocked, Conflicted, and
/// CompletedWithIssues reports are driven through the same step engine as the
/// initial run; Complete and Aborted reports come back untouched and an
/// unknown id is NotFound. Unlike a plain replay, a conflicted step re-reads
/// its durable plan and publishes once every conflict is resolved; a stale
/// resolved plan is replanned with `merge_replan`, which keeps resolutions
/// whose conflict inputs are unchanged.
pub(crate) fn continue_run(repo: &Repository, operation_id: &str) -> io::Result<FanInReport> {
    let stored = read_report(repo, operation_id)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("agentvfs: fan-in operation '{operation_id}' not found"),
        )
    })?;
    if matches!(
        stored.report.status,
        FanInReportStatus::Complete | FanInReportStatus::Aborted
    ) {
        return Ok(stored.report);
    }
    let report = stored.report.clone();
    let mut writer = ReportWriter::seeded(repo, Some(stored));
    drive_steps(repo, &mut writer, report, true)
}

/// Branch-clean gate, explicit Running, then the shared step engine. With
/// `resume` unset (initial run and replays) conflicted steps are left as
/// they are; with it set, continue semantics apply.
fn drive_steps(
    repo: &Repository,
    writer: &mut ReportWriter<'_>,
    mut report: FanInReport,
    resume: bool,
) -> io::Result<FanInReport> {
    repo.assert_branch_clean(&report.target_branch)?;
    report.status = FanInReportStatus::Running;
    writer.write(&report)?;

    let mut index = 0;
    while index < report.steps.len() {
        let mut attempts = 0;
        loop {
            let plan = match report.steps[index].status.clone() {
                FanInStepStatus::Pending => {
                    let source = report.steps[index].source_commit;
                    match repo.prepare_merge_plan_from_commit_with_provenance(
                        source,
                        &report.target_branch,
                        &report.provenance,
                    ) {
                        Ok(plan) => {
                            report.steps[index].status =
                                FanInStepStatus::Planned { plan: plan.clone() };
                            writer.write(&report)?;
                            plan
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                            ) =>
                        {
                            report.steps[index].status = FanInStepStatus::Failed {
                                reason: error.to_string(),
                            };
                            writer.write(&report)?;
                            break;
                        }
                        Err(error) => return Err(error),
                    }
                }
                FanInStepStatus::Planned { plan } => plan,
                FanInStepStatus::Conflicted { .. } if !resume => break,
                FanInStepStatus::Conflicted { plan } => {
                    match resume_conflicted(repo, writer, &mut report, index, &plan)? {
                        ResumedConflict::Drive => plan,
                        ResumedConflict::NextStep => break,
                        ResumedConflict::Rebuild => continue,
                    }
                }
                FanInStepStatus::Failed { .. } => break,
                FanInStepStatus::Integrated { .. } => break,
            };
            let plan = match repo.store().read_merge_plan(&plan.id) {
                Ok(stored) => stored.plan,
                Err(CasError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    write_merge_plan(repo, &plan)?;
                    plan
                }
                Err(error) => return Err(map_cas(error)),
            };
            report.steps[index].status = FanInStepStatus::Planned { plan: plan.clone() };
            writer.write(&report)?;

            if plan.unresolved() {
                report.steps[index].status = FanInStepStatus::Conflicted { plan };
                if report.conflict_policy == FanInConflictPolicy::Stop {
                    report.status = FanInReportStatus::Conflicted;
                    report.final_head = target_head(repo, &report.target_branch)?;
                }
                writer.write(&report)?;
                if report.status == FanInReportStatus::Conflicted {
                    return Ok(report);
                }
                break;
            }

            let current = target_head(repo, &report.target_branch)?;
            if let Some(commit) = find_publication(repo, &plan, current)? {
                repo.merge_abort(&plan.id)?;
                finish_step(repo, writer, &mut report, index, commit, plan.kind)?;
                break;
            }

            if current != plan.ours {
                if resume && !plan.conflicts.is_empty() {
                    match replan_resolved_after_miss(
                        repo,
                        writer,
                        &mut report,
                        index,
                        &plan,
                        &mut attempts,
                    )? {
                        ResumePlanAction::Retry => continue,
                        ResumePlanAction::NextStep => break,
                        ResumePlanAction::Return => return Ok(report),
                    }
                }
                repo.merge_abort(&plan.id)?;
                attempts += 1;
                if attempts >= MAX_PLAN_ATTEMPTS {
                    return blocked(repo, writer, &mut report, index);
                }
                report.steps[index].status = FanInStepStatus::Pending;
                writer.write(&report)?;
                continue;
            }

            repo.fire_fan_in_replan_hook()?;
            match repo.merge_commit_with_provenance(&plan.id, &report.provenance) {
                Ok(published) => {
                    finish_step(repo, writer, &mut report, index, published.commit, plan.kind)?;
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if resume && !plan.conflicts.is_empty() {
                        match replan_resolved_after_miss(
                            repo,
                            writer,
                            &mut report,
                            index,
                            &plan,
                            &mut attempts,
                        )? {
                            ResumePlanAction::Retry => continue,
                            ResumePlanAction::NextStep => break,
                            ResumePlanAction::Return => return Ok(report),
                        }
                    }
                    repo.merge_abort(&plan.id)?;
                    attempts += 1;
                    if attempts >= MAX_PLAN_ATTEMPTS {
                        return blocked(repo, writer, &mut report, index);
                    }
                    report.steps[index].status = FanInStepStatus::Pending;
                    writer.write(&report)?;
                }
                Err(error) => return Err(error),
            }
        }
        index += 1;
    }

    let has_issues = report.steps.iter().any(|step| {
        matches!(
            &step.status,
            FanInStepStatus::Conflicted { .. } | FanInStepStatus::Failed { .. }
        )
    });
    report.status = if has_issues {
        FanInReportStatus::CompletedWithIssues
    } else {
        FanInReportStatus::Complete
    };
    report.final_head = target_head(repo, &report.target_branch)?;
    writer.write(&report)?;
    Ok(report)
}

pub(crate) fn abort(repo: &Repository, operation_id: &str) -> io::Result<FanInReport> {
    let mut report = read_report(repo, operation_id)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("agentvfs: fan-in operation '{operation_id}' not found"),
            )
        })?
        .report;
    if report.status == FanInReportStatus::Complete || report.status == FanInReportStatus::Aborted {
        return Ok(report);
    }
    for index in 0..report.steps.len() {
        let plan = match &report.steps[index].status {
            FanInStepStatus::Planned { plan } | FanInStepStatus::Conflicted { plan } => {
                Some(plan.clone())
            }
            _ => None,
        };
        if let Some(plan) = plan {
            repo.merge_abort(&plan.id)?;
            report.steps[index].status = FanInStepStatus::Pending;
            write_report(repo, &report)?;
        }
    }
    report.status = FanInReportStatus::Aborted;
    write_report(repo, &report)?;
    Ok(report)
}

pub(crate) fn forget(repo: &Repository, operation_id: &str) -> io::Result<bool> {
    let report = read_report(repo, operation_id)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("agentvfs: fan-in operation '{operation_id}' not found"),
            )
        })?
        .report;
    if matches!(
        report.status,
        FanInReportStatus::Running | FanInReportStatus::Blocked
    ) || report.steps.iter().any(|step| {
        matches!(
            &step.status,
            FanInStepStatus::Planned { .. } | FanInStepStatus::Conflicted { .. }
        )
    }) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "agentvfs: abort an active or conflicted fan-in before forgetting it",
        ));
    }
    let _control = repo.lock();
    repo.store()
        .delete_fan_in_report(operation_id)
        .map_err(map_cas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commit::Commit;
    use crate::merge_state::MergePlanStatus;
    use crate::object_store::ObjectStore;
    use crate::repository::CommitProvenance;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::Duration;

    fn step_tree(store: &ObjectStore, files: &[(&[u8], &[u8])]) -> Hash {
        let tree = WorkingTree::new();
        for (path, body) in files {
            tree.upsert(
                path,
                Entry {
                    kind: EntryKind::Blob,
                    hash: store.write_blob(body).unwrap(),
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    attrs: None,
                },
            );
        }
        crate::tree_serialize::serialize_working_tree_v2(&tree, store, &mut Vec::new(), None)
            .unwrap()
    }

    /// One thread that runs the three step-side helpers a fan-in step calls
    /// outside `merge_commit`. The first channel fires before the first
    /// call, so a timeout on the second is a blocked helper and not a thread
    /// that never started.
    fn spawn_step_helpers(
        repo: &Arc<Repository>,
        report: FanInReport,
        plan: MergePlan,
        head: Hash,
    ) -> (
        mpsc::Receiver<()>,
        mpsc::Receiver<io::Result<()>>,
        std::thread::JoinHandle<()>,
    ) {
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let repo = Arc::clone(repo);
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = write_report(&repo, &report)
                .map(|_| ())
                .and_then(|()| write_merge_plan(&repo, &plan))
                .and_then(|()| find_publication(&repo, &plan, head).map(|_| ()));
            done_tx.send(result).unwrap();
        });
        (started_rx, done_rx, handle)
    }

    #[test]
    fn report_plan_and_publication_probe_share_the_commit_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let repo = Arc::new(Repository::new(store));
        let head = repo
            .commit_tree("main", step_tree(repo.store(), &[(b"/f", b"one")]))
            .unwrap()
            .commit;
        let report = FanInReport {
            operation_id: "op-gate".to_string(),
            target_branch: "main".to_string(),
            initial_head: head,
            final_head: head,
            conflict_policy: FanInConflictPolicy::Stop,
            provenance: CommitProvenance::default(),
            steps: Vec::new(),
            status: FanInReportStatus::Running,
        };
        let plan = MergePlan {
            id: crate::hash::ZERO_HASH,
            target_branch: "main".to_string(),
            base: head,
            ours: head,
            theirs: head,
            kind: MergeKind::UpToDate,
            tree: None,
            prepared_commit: None,
            status: MergePlanStatus::Ready,
            conflicts: Vec::new(),
        };

        let shared = repo.lock_shared();
        let (started, done, worker) = spawn_step_helpers(&repo, report.clone(), plan.clone(), head);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        done.recv_timeout(Duration::from_secs(10))
            .expect("the step helpers must complete while a commit holds the shared gate")
            .expect("step helpers");
        drop(shared);
        worker.join().unwrap();

        let exclusive = repo.lock();
        let (started, done, worker) = spawn_step_helpers(&repo, report, plan, head);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            done.recv_timeout(Duration::from_millis(250)).is_err(),
            "the exclusive gate must still exclude the step helpers"
        );
        drop(exclusive);
        done.recv_timeout(Duration::from_secs(10))
            .expect("the helpers must run once the exclusive gate drops")
            .expect("step helpers");
        worker.join().unwrap();
    }

    #[test]
    fn unchanged_report_skips_the_pointer_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let repo = Arc::new(Repository::new(store));
        let head = repo
            .commit_tree("main", step_tree(repo.store(), &[(b"/f", b"one")]))
            .unwrap()
            .commit;
        let report = FanInReport {
            operation_id: "op-unchanged-report".to_string(),
            target_branch: "main".to_string(),
            initial_head: head,
            final_head: head,
            conflict_policy: FanInConflictPolicy::Stop,
            provenance: CommitProvenance::default(),
            steps: Vec::new(),
            status: FanInReportStatus::Running,
        };
        let durable = repo.store().write_fan_in_report(&report).unwrap();
        let key = crate::fan_in::fan_in_operation_key(&report.operation_id).unwrap();
        let locks = repo.store().root().join("fanin-locks");
        std::fs::create_dir_all(&locks).unwrap();
        let lock_file = std::fs::File::create(locks.join(format!("{:02x}.lock", key.0[0]))).unwrap();
        lock_file.lock().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut writer = ReportWriter::seeded(&repo, Some(durable));
            let result = writer.write(&report);
            done_tx.send(result).unwrap();
        });
        let early = done_rx.recv_timeout(Duration::from_millis(250));
        drop(lock_file);
        worker.join().expect("report writer thread");
        early
            .expect("an unchanged report must not read or lock its pointer")
            .expect("unchanged write");
    }

    /// The ancestry walk stops at the plan's two parents: what a plan
    /// publishes sits at or above both, so nothing below them is ever read.
    /// Corrupting the commits below them turns an unbounded walk into an
    /// error and leaves a bounded one untouched — which is how this pins the
    /// bound without a counter.
    #[test]
    fn find_publication_stops_at_the_plans_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let repo = Repository::new(store);
        let mut chain = Vec::new();
        for i in 0..6u32 {
            chain.push(
                repo.commit_tree(
                    "main",
                    step_tree(repo.store(), &[(b"/f", format!("c{i}").as_bytes())]),
                )
                .unwrap()
                .commit,
            );
        }
        // `feature` diverges below `ours` (chain[3]), so its history reaches
        // into the commits that are about to become unreadable.
        repo.store().write_ref("feature", &chain[2]).unwrap();
        let theirs = repo
            .commit_tree(
                "feature",
                step_tree(repo.store(), &[(b"/f", b"base"), (b"/theirs", b"t")]),
            )
            .unwrap()
            .commit;
        let ours = chain[3];
        for hash in &chain[..3] {
            // Objects are read-only files, so replace them by rename (which
            // needs only the directory) rather than by writing in place.
            let path = repo.store().object_path(hash);
            let junk = path.with_extension("junk");
            std::fs::write(&junk, b"not a commit").unwrap();
            std::fs::rename(&junk, &path).unwrap();
        }
        let tree = step_tree(
            repo.store(),
            &[(b"/f", b"base"), (b"/ours", b"o"), (b"/theirs", b"t")],
        );
        let plan = MergePlan {
            id: crate::hash::ZERO_HASH,
            target_branch: "main".to_string(),
            base: chain[2],
            ours,
            theirs,
            kind: MergeKind::Merge,
            tree: Some(tree),
            prepared_commit: None,
            status: MergePlanStatus::Ready,
            conflicts: Vec::new(),
        };

        // Nothing published yet: the walk reads head..ours and stops.
        assert_eq!(find_publication(&repo, &plan, chain[5]).unwrap(), None);

        // The plan's commit is published and the head moves past it.
        let published = repo
            .store()
            .write_commit(&Commit::new(tree, vec![ours, theirs], 1))
            .unwrap();
        repo.store().write_ref("main", &published).unwrap();
        let head = repo
            .commit_tree(
                "main",
                step_tree(
                    repo.store(),
                    &[
                        (b"/f", b"base"),
                        (b"/ours", b"o"),
                        (b"/theirs", b"t"),
                        (b"/after", b"a"),
                    ],
                ),
            )
            .unwrap()
            .commit;
        assert_eq!(
            find_publication(&repo, &plan, head).unwrap(),
            Some(published)
        );
    }
}
