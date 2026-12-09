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
fn write_report(repo: &Repository, report: &FanInReport) -> io::Result<StoredFanInReport> {
    let _control = repo.lock();
    write_report_control_held(repo, report, None)
}

fn report_object_hash(report: &FanInReport) -> io::Result<Hash> {
    crate::fan_in::fan_in_report_object_hash(report).map_err(map_cas)
}

/// Durable-report writer for one fan-in operation that skips a rewrite whose
/// body is already the durable one.
///
/// `write_fan_in_report` publishes `blake3("fplan" || body)` and repoints
/// `fanins/<key>` at it, so a report whose encoded body hashes to the hash the
/// pointer already names is a no-op for every reader. Republishing it anyway
/// costs a pack fsync pair, a pointer tmp fsync and a directory fsync, plus one
/// more retained body generation in the store. The step engine reaches exactly
/// that state on the happy path — the plan read back from the store is the plan
/// the step was just recorded with — so the skip is the common case, not a
/// corner: at 128 sources it is half of all report writes.
struct ReportWriter<'a> {
    repo: &'a Repository,
    /// State hash of the report this writer last published.
    state: Option<Hash>,
    /// The durable state as last published: the store appends only the delta
    /// against it instead of reloading the journal chain.
    durable: Option<StoredFanInReport>,
}

impl<'a> ReportWriter<'a> {
    /// Seed from the state just read from or written to the store.
    fn seeded(repo: &'a Repository, durable: Option<StoredFanInReport>) -> io::Result<Self> {
        let state = match &durable {
            Some(stored) => Some(report_object_hash(&stored.report)?),
            None => None,
        };
        Ok(Self {
            repo,
            state,
            durable,
        })
    }

    fn write(&mut self, report: &FanInReport) -> io::Result<()> {
        let hash = report_object_hash(report)?;
        if self.state == Some(hash) {
            return Ok(());
        }
        let _control = self.repo.lock();
        let stored = write_report_control_held(self.repo, report, self.durable.as_ref())?;
        self.state = Some(hash);
        self.durable = Some(stored);
        Ok(())
    }
}

fn write_merge_plan(repo: &Repository, plan: &MergePlan) -> io::Result<()> {
    let _control = repo.lock();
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
    let _control = repo.lock();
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

fn find_publication(
    repo: &Repository,
    plan: &MergePlan,
    target_head: Hash,
) -> io::Result<Option<Hash>> {
    let _control = repo.lock();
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
    let mut writer = ReportWriter::seeded(repo, Some(stored))?;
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
    let mut writer = ReportWriter::seeded(repo, Some(stored))?;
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
