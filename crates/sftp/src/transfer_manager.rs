use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use macsftp_core::{
    AppEvent, ConflictDecision, ConflictPolicy, ConflictRequestId, ConnectionKey, ErrorCode,
    StartTransferCommand, TabId, Timestamp, TransferBandwidthLimits, TransferDirection,
    TransferEndpoint, TransferFailure, TransferId, TransferJob, TransferPlanId,
    TransferPlanSnapshot, UserFacingError,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::bandwidth::BandwidthLimiter;
use crate::pool::{ConnectionManager, IdleChannelLease, SharedConnection, TransferChannelBudget};
use crate::session_actor::RemoteSessionRequest;
use crate::transfer_job::{
    ConflictResolution, ConflictWaiter, PlanTransferFacts, ResumeCheckpoint, STOP_REASON_CANCEL,
    STOP_REASON_NONE, STOP_REASON_PAUSE, TransferConflictContext, TransferJobOutcome,
    TransferSessionSlot, cleanup_paused_local_part, cleanup_paused_remote_part, is_pause_requested,
    open_transfer_session, run_local_copy_job, run_remote_relay_job, run_transfer_job,
};
use crate::transfer_planner::{new_plan, plan_local_copy, plan_local_upload};

pub(crate) const MAX_CONCURRENT_TRANSFERS: usize = 12;
pub(crate) const MAX_CONCURRENT_PER_PLAN: usize = 8;
/// OpenSSH counts each subsystem request against `MaxSessions` (10 by default)
/// and the browsing session holds one channel of its own. Staying at nine
/// leaves room for it and keeps a tenth slot free for anything the server
/// opens on its side; more transfer channels than this make channel opens fail
/// on servers that keep the default.
#[cfg(test)]
const MAX_CHANNELS_PER_CONNECTION: usize = crate::pool::DEFAULT_MAX_CHANNELS_PER_CONNECTION;
/// Maximum number of times a job may be automatically re-queued after
/// reducing per-connection channel concurrency on a concurrent failure.
const MAX_CONCURRENCY_BACKOFF_RETRIES: u8 = 2;
/// Idle sessions held per plan. Jobs of one plan run at most
/// [`MAX_CONCURRENT_PER_PLAN`] at a time, so keeping that many is all a later
/// job can use; the rest are closed instead of pinning server processes.
const MAX_IDLE_SESSIONS_PER_PLAN: usize = MAX_CONCURRENT_PER_PLAN;
/// Narrow seam for looking up the live browsing session's request channel
/// for a `(TabId, session_epoch)` pair.
pub(crate) trait TransferSessionSource: Send + Sync + 'static {
    fn session_request_tx(
        &self,
        tab_id: TabId,
        session_epoch: u64,
    ) -> Option<flume::Sender<RemoteSessionRequest>>;
}

pub(crate) enum TransferManagerRequest {
    Start(Box<StartTransferCommand>),
    Cancel {
        transfer_id: TransferId,
        /// Plan the cancelled job belongs to, when the runtime knows it.
        plan_id: Option<TransferPlanId>,
    },
    Retry {
        transfer_id: TransferId,
    },
    PausePlan {
        plan_id: TransferPlanId,
    },
    ResumePlan {
        plan_id: TransferPlanId,
    },
    PauseAll,
    ResumeAll,
    SetBandwidthLimits(TransferBandwidthLimits),
    ResolveConflict {
        request_id: ConflictRequestId,
        decision: ConflictDecision,
    },
}

struct PlanningPlan {
    root_job_id: TransferId,
    cancel: CancellationToken,
    paused: bool,
    cancelled_children: HashSet<TransferId>,
    retry_command: StartTransferCommand,
}

struct PlanningFinished {
    plan_id: TransferPlanId,
    outcome: PlanningOutcome,
}

#[derive(Clone)]
enum TransferTarget {
    Remote(Arc<SharedConnection>),
    DualRemote {
        source: Arc<SharedConnection>,
        destination: Arc<SharedConnection>,
    },
    LocalOnly,
}

enum RetryConnection {
    Remote {
        connection_key: ConnectionKey,
        connection: Weak<SharedConnection>,
    },
    DualRemote {
        source_key: ConnectionKey,
        source: Weak<SharedConnection>,
        destination_key: ConnectionKey,
        destination: Weak<SharedConnection>,
    },
    LocalOnly,
}

enum PlanningOutcome {
    Cancelled,
    Failed,
    HandoffFailed {
        jobs: Vec<TransferJob>,
        error: UserFacingError,
    },
    Ready {
        target: TransferTarget,
        jobs: Vec<TransferJob>,
    },
}

pub(crate) struct QueuedTransfer {
    target: TransferTarget,
    plan_id: TransferPlanId,
    job: TransferJob,
    backoff_retries: u8,
}

struct RunningTransfer {
    plan_id: TransferPlanId,
    cancel: CancellationToken,
    stop_reason: Arc<AtomicU8>,
}

struct PausedJob {
    target: RetryConnection,
    job: TransferJob,
    checkpoint: Option<ResumeCheckpoint>,
}

#[derive(Default)]
struct PausedPlan {
    planning_command: Option<StartTransferCommand>,
    jobs: Vec<PausedJob>,
}

/// An open transfer SFTP session cached for reuse by later jobs of the same
/// plan, paired with its [`IdleChannelLease`] so the connection's channel
/// count stays accurate until the session is reactivated or dropped.
struct PooledTransferSession {
    // Declared before `lease` so dropping the pooled session closes the
    // SFTP channel before decrementing `idle_transfers`.
    slot: Arc<TransferSessionSlot>,
    lease: IdleChannelLease,
}

impl PooledTransferSession {
    fn new(slot: Arc<TransferSessionSlot>, lease: IdleChannelLease) -> Self {
        Self { slot, lease }
    }

    fn direction(&self) -> TransferDirection {
        self.slot.direction()
    }

    fn connection(&self) -> &Arc<SharedConnection> {
        self.lease.connection()
    }
}

struct CompletedTransfer {
    transfer_id: TransferId,
    retry_route: Option<RetryRoute>,
    /// Set when a job failed under multi-channel concurrency and was
    /// automatically re-queued at a lower per-connection channel cap.
    auto_requeue: Option<QueuedTransfer>,
    trimmed_channel_cap: Option<usize>,
    /// Set when the job finished cleanly and its session(s) can serve later
    /// jobs of the same plan.
    reusable_sessions: Vec<PooledTransferSession>,
    /// Set when a plan root directory conflict was resolved with `Rename`,
    /// carrying `(old_root, new_root)` so queued children can be rewritten
    /// before any of them start.
    renamed_root: Option<(TransferEndpoint, TransferEndpoint)>,
    /// Set when the job stopped cooperatively due to `PausePlan` / `PauseAll`.
    paused_job: Option<PausedJob>,
}

struct RetryRoute {
    target: RetryConnection,
    plan_id: TransferPlanId,
    job: TransferJob,
}

pub(crate) struct TransferManager {
    event_tx: flume::Sender<AppEvent>,
    connection_manager: Arc<ConnectionManager>,
    session_source: Arc<dyn TransferSessionSource>,
    next_plan_id: u64,
    next_transfer_id: Arc<AtomicU64>,
    next_conflict_id: Arc<AtomicU64>,
    planning_plans: HashMap<TransferPlanId, PlanningPlan>,
    planning_tasks: tokio::task::JoinSet<PlanningFinished>,
    planning_task_ids: HashMap<tokio::task::Id, TransferPlanId>,
    planning_retries: HashMap<TransferId, StartTransferCommand>,
    pending: VecDeque<QueuedTransfer>,
    pending_per_plan: HashMap<TransferPlanId, usize>,
    pending_roots: HashSet<TransferId>,
    running: HashMap<TransferId, RunningTransfer>,
    running_per_plan: HashMap<TransferPlanId, usize>,
    /// Supervised running transfer tasks so a panic or unexpected abort always
    /// reports a `JoinError` with its task ID, reclaiming `running` and
    /// `running_per_plan` slots and notifying the UI with `TransferFailed`.
    running_tasks: tokio::task::JoinSet<CompletedTransfer>,
    running_task_ids: HashMap<tokio::task::Id, TransferId>,
    /// First job a planner emitted for a plan. For folder transfers this is the
    /// directory job that removes and recreates the destination, so it must
    /// finish before any child of that plan starts.
    plan_root_jobs: HashMap<TransferPlanId, TransferId>,
    /// Synthetic planning root job ID emitted in `TransferPlanStarted` for each
    /// plan. Kept separately from `plan_root_jobs` so a late cancel aimed at the
    /// synthetic root during the planning->enqueue handoff still cancels the whole
    /// plan, while cancelling the first child file job (`jobs[0].id`) only cancels
    /// that single child.
    plan_cancel_roots: HashMap<TransferPlanId, TransferId>,
    /// Plans whose non-root job has started at least once. A retried root must
    /// not clear the destination again after children wrote into it.
    plan_children_started: HashSet<TransferPlanId>,
    retry_routes: HashMap<TransferId, RetryRoute>,
    /// Sessions a plan has finished with, available to its queued jobs.
    /// Dropped as soon as the plan has no pending or running work left.
    idle_sessions: HashMap<TransferPlanId, Vec<PooledTransferSession>>,
    /// Verified directories and confirmed atomic hardlink support shared
    /// across concurrent workers of the same plan to eliminate redundant RTTs.
    plan_facts: HashMap<TransferPlanId, PlanTransferFacts>,
    plan_policies: Arc<Mutex<HashMap<TransferPlanId, ConflictPolicy>>>,
    conflict_waiters: Arc<Mutex<HashMap<ConflictRequestId, ConflictWaiter>>>,
    bandwidth: Arc<BandwidthLimiter>,
    paused_plans: HashMap<TransferPlanId, PausedPlan>,
    resume_checkpoints: HashMap<TransferId, ResumeCheckpoint>,
}

impl TransferManager {
    pub(crate) fn new(
        event_tx: flume::Sender<AppEvent>,
        next_conflict_id: Arc<AtomicU64>,
        connection_manager: Arc<ConnectionManager>,
        session_source: Arc<dyn TransferSessionSource>,
    ) -> Self {
        Self {
            event_tx,
            connection_manager,
            session_source,
            next_plan_id: 1,
            next_transfer_id: Arc::new(AtomicU64::new(1)),
            next_conflict_id,
            planning_plans: HashMap::new(),
            planning_tasks: tokio::task::JoinSet::new(),
            planning_task_ids: HashMap::new(),
            planning_retries: HashMap::new(),
            pending: VecDeque::new(),
            pending_per_plan: HashMap::new(),
            pending_roots: HashSet::new(),
            running: HashMap::new(),
            running_per_plan: HashMap::new(),
            running_tasks: tokio::task::JoinSet::new(),
            running_task_ids: HashMap::new(),
            plan_root_jobs: HashMap::new(),
            plan_cancel_roots: HashMap::new(),
            plan_children_started: HashSet::new(),
            retry_routes: HashMap::new(),
            idle_sessions: HashMap::new(),
            plan_facts: HashMap::new(),
            plan_policies: Arc::new(Mutex::new(HashMap::new())),
            conflict_waiters: Arc::new(Mutex::new(HashMap::new())),
            bandwidth: Arc::new(BandwidthLimiter::unlimited()),
            paused_plans: HashMap::new(),
            resume_checkpoints: HashMap::new(),
        }
    }

    pub(crate) async fn run(mut self, request_rx: flume::Receiver<TransferManagerRequest>) {
        loop {
            tokio::select! {
                request = request_rx.recv_async() => {
                    let Ok(request) = request else {
                        break;
                    };
                    self.handle_request(request, true).await;
                    self.start_queued().await;
                }
                Some(finished) = self.planning_tasks.join_next(), if !self.planning_tasks.is_empty() => {
                    self.handle_planning_join_result(finished).await;
                    self.start_queued().await;
                }
                Some(completed) = self.running_tasks.join_next(), if !self.running_tasks.is_empty() => {
                    self.handle_task_join_result(completed).await;
                    self.start_queued().await;
                }
            }
        }

        for planning in self.planning_plans.values() {
            planning.cancel.cancel();
        }
        for running in self.running.values() {
            running
                .stop_reason
                .store(STOP_REASON_CANCEL, Ordering::Release);
            running.cancel.cancel();
        }
        let paused: Vec<PausedPlan> = self.paused_plans.drain().map(|(_, plan)| plan).collect();
        for plan in paused {
            for job in plan.jobs {
                if let Some(checkpoint) = job.checkpoint {
                    self.cleanup_paused_checkpoint(
                        &job.target,
                        job.job.direction,
                        job.job.id,
                        checkpoint,
                    )
                    .await;
                }
            }
        }
    }

    fn spawn_transfer_task<F>(&mut self, transfer_id: TransferId, future: F)
    where
        F: std::future::Future<Output = CompletedTransfer> + Send + 'static,
    {
        let abort_handle = self.running_tasks.spawn(future);
        self.running_task_ids.insert(abort_handle.id(), transfer_id);
    }

    fn spawn_planning_task<F>(&mut self, plan_id: TransferPlanId, future: F)
    where
        F: std::future::Future<Output = PlanningFinished> + Send + 'static,
    {
        let abort_handle = self.planning_tasks.spawn(future);
        self.planning_task_ids.insert(abort_handle.id(), plan_id);
    }

    async fn handle_planning_join_result(
        &mut self,
        result: Result<PlanningFinished, tokio::task::JoinError>,
    ) {
        match result {
            Ok(finished) => {
                self.planning_task_ids
                    .retain(|_, &mut pid| pid != finished.plan_id);
                self.handle_planning_finished(finished).await;
            }
            Err(join_error) => {
                let task_id = join_error.id();
                let Some(plan_id) = self.planning_task_ids.remove(&task_id) else {
                    warn!(
                        task_id = %task_id,
                        cancelled = join_error.is_cancelled(),
                        panicked = join_error.is_panic(),
                        "untracked planning task terminated abnormally"
                    );
                    return;
                };
                warn!(
                    plan_id = plan_id.0,
                    cancelled = join_error.is_cancelled(),
                    panicked = join_error.is_panic(),
                    "transfer planning task terminated abnormally; cleaning up plan state"
                );
                self.handle_planning_finished(PlanningFinished {
                    plan_id,
                    outcome: PlanningOutcome::Failed,
                })
                .await;
            }
        }
    }

    async fn handle_task_join_result(
        &mut self,
        result: Result<CompletedTransfer, tokio::task::JoinError>,
    ) {
        match result {
            Ok(completed) => {
                self.running_task_ids
                    .retain(|_, &mut tid| tid != completed.transfer_id);
                self.handle_completed(completed);
            }
            Err(join_error) => {
                let task_id = join_error.id();
                let Some(transfer_id) = self.running_task_ids.remove(&task_id) else {
                    warn!(
                        task_id = %task_id,
                        cancelled = join_error.is_cancelled(),
                        panicked = join_error.is_panic(),
                        "untracked transfer task terminated abnormally"
                    );
                    return;
                };
                warn!(
                    transfer_id = transfer_id.0,
                    cancelled = join_error.is_cancelled(),
                    panicked = join_error.is_panic(),
                    "transfer task terminated abnormally; reclaiming concurrency slot"
                );
                let error = UserFacingError::new(
                    ErrorCode::Unknown,
                    "Transfer Interrupted Unexpectedly",
                    "This transfer stopped due to an unexpected internal error. Try again.",
                )
                .with_retryable(false);
                if let Err(send_error) = self
                    .event_tx
                    .send_async(AppEvent::TransferFailed(TransferFailure {
                        transfer_id,
                        error,
                    }))
                    .await
                {
                    warn!(
                        error = %send_error,
                        transfer_id = transfer_id.0,
                        "abnormal transfer failure event dropped"
                    );
                }
                self.handle_completed(CompletedTransfer {
                    transfer_id,
                    retry_route: None,
                    auto_requeue: None,
                    trimmed_channel_cap: None,
                    reusable_sessions: Vec::new(),
                    renamed_root: None,
                    paused_job: None,
                });
            }
        }
    }

    async fn handle_request(&mut self, request: TransferManagerRequest, spawn_planning: bool) {
        match request {
            TransferManagerRequest::Start(command) => {
                self.start_transfer(*command, spawn_planning).await;
            }
            TransferManagerRequest::Cancel {
                transfer_id,
                plan_id,
            } => {
                if let Some((&_planning_plan_id, planning)) = self
                    .planning_plans
                    .iter_mut()
                    .find(|(id, plan)| plan.root_job_id == transfer_id || plan_id == Some(**id))
                {
                    if planning.root_job_id == transfer_id {
                        planning.cancel.cancel();
                    } else {
                        planning.cancelled_children.insert(transfer_id);
                    }
                    return;
                }
                if let Some(plan_id) = self.plan_of_root(transfer_id) {
                    self.cancel_plan(plan_id).await;
                    return;
                }
                if let Some(target_plan_id) = plan_id
                    .filter(|id| self.paused_plans.contains_key(id))
                    .or_else(|| {
                        self.paused_plans
                            .iter()
                            .find(|(_, paused)| {
                                paused.jobs.iter().any(|entry| entry.job.id == transfer_id)
                            })
                            .map(|(id, _)| *id)
                    })
                {
                    self.cancel_plan(target_plan_id).await;
                    return;
                }
                if let Some(position) = self
                    .pending
                    .iter()
                    .position(|transfer| transfer.job.id == transfer_id)
                {
                    let plan_id = self.remove_pending(position).map(|queued| queued.plan_id);
                    if let Err(error) = self
                        .event_tx
                        .send_async(AppEvent::TransferSkipped { transfer_id })
                        .await
                    {
                        warn!(error = %error, "queued transfer cancellation event dropped");
                    }
                    if let Some(plan_id) = plan_id {
                        self.cleanup_plan_if_idle(plan_id);
                    }
                } else if let Some(running) = self.running.get(&transfer_id) {
                    running
                        .stop_reason
                        .store(STOP_REASON_CANCEL, Ordering::Release);
                    running.cancel.cancel();
                }
            }
            TransferManagerRequest::PausePlan { plan_id } => {
                self.pause_plan(plan_id).await;
            }
            TransferManagerRequest::ResumePlan { plan_id } => {
                self.resume_plan(plan_id, spawn_planning).await;
            }
            TransferManagerRequest::PauseAll => {
                let mut plan_ids: Vec<TransferPlanId> = self
                    .planning_plans
                    .keys()
                    .chain(self.pending_per_plan.keys())
                    .chain(self.running_per_plan.keys())
                    .copied()
                    .collect();
                plan_ids.sort_unstable_by_key(|id| id.0);
                plan_ids.dedup();
                for plan_id in plan_ids {
                    self.pause_plan(plan_id).await;
                }
            }
            TransferManagerRequest::ResumeAll => {
                let mut plan_ids: Vec<TransferPlanId> = self.paused_plans.keys().copied().collect();
                plan_ids.sort_unstable_by_key(|id| id.0);
                for plan_id in plan_ids {
                    self.resume_plan(plan_id, spawn_planning).await;
                }
            }
            TransferManagerRequest::SetBandwidthLimits(limits) => {
                self.bandwidth.set_limits(limits);
            }
            TransferManagerRequest::Retry { transfer_id } => {
                if let Some(command) = self.planning_retries.remove(&transfer_id) {
                    self.start_transfer(command, spawn_planning).await;
                    return;
                }
                if let Some(route) = self.retry_routes.remove(&transfer_id) {
                    match &route.target {
                        RetryConnection::LocalOnly => {
                            self.enqueue(
                                TransferTarget::LocalOnly,
                                route.plan_id,
                                vec![route.job],
                                false,
                                None,
                                &HashSet::new(),
                            )
                            .await;
                        }
                        RetryConnection::Remote {
                            connection_key,
                            connection,
                        } => {
                            let resolved = connection
                                .upgrade()
                                .filter(|connection| !connection.connection_lost.is_cancelled())
                                .or_else(|| self.connection_manager.connected(connection_key));
                            if let Some(connection) = resolved {
                                self.enqueue(
                                    TransferTarget::Remote(connection),
                                    route.plan_id,
                                    vec![route.job],
                                    false,
                                    None,
                                    &HashSet::new(),
                                )
                                .await;
                            } else {
                                self.retry_routes.insert(transfer_id, route);
                                let error = UserFacingError::new(
                                    ErrorCode::ChannelClosed,
                                    "Reconnect before retrying",
                                    "The previous connection is no longer available. Reconnect this profile and retry the transfer.",
                                )
                                .with_retryable(true);
                                if let Err(send_error) = self
                                    .event_tx
                                    .send_async(AppEvent::TransferFailed(TransferFailure {
                                        transfer_id,
                                        error,
                                    }))
                                    .await
                                {
                                    warn!(error = %send_error, "transfer retry failure event dropped");
                                }
                            }
                        }
                        RetryConnection::DualRemote {
                            source_key,
                            source,
                            destination_key,
                            destination,
                        } => {
                            let resolved_source = source
                                .upgrade()
                                .filter(|connection| !connection.connection_lost.is_cancelled())
                                .or_else(|| self.connection_manager.connected(source_key));
                            let resolved_destination = destination
                                .upgrade()
                                .filter(|connection| !connection.connection_lost.is_cancelled())
                                .or_else(|| self.connection_manager.connected(destination_key));
                            if let (Some(source), Some(destination)) =
                                (resolved_source, resolved_destination)
                            {
                                self.enqueue(
                                    TransferTarget::DualRemote {
                                        source,
                                        destination,
                                    },
                                    route.plan_id,
                                    vec![route.job],
                                    false,
                                    None,
                                    &HashSet::new(),
                                )
                                .await;
                            } else {
                                self.retry_routes.insert(transfer_id, route);
                                let error = UserFacingError::new(
                                    ErrorCode::ChannelClosed,
                                    "Reconnect before retrying",
                                    "One or both remote connections are no longer available. Reconnect both servers and retry the transfer.",
                                )
                                .with_retryable(true);
                                if let Err(send_error) = self
                                    .event_tx
                                    .send_async(AppEvent::TransferFailed(TransferFailure {
                                        transfer_id,
                                        error,
                                    }))
                                    .await
                                {
                                    warn!(error = %send_error, "dual-remote transfer retry failure event dropped");
                                }
                            }
                        }
                    }
                }
            }
            TransferManagerRequest::ResolveConflict {
                request_id,
                decision,
            } => {
                if let Ok(mut waiters) = self.conflict_waiters.lock()
                    && let Some(waiter) = waiters.remove(&request_id)
                    && waiter
                        .sender
                        .send(ConflictResolution::Decision(decision))
                        .is_err()
                {
                    warn!("conflict decision receiver was dropped");
                }
            }
        }
    }

    async fn start_transfer(&mut self, command: StartTransferCommand, spawn_planning: bool) {
        let direction = command.direction;
        let is_local_only = direction == TransferDirection::LocalCopy;
        let is_remote_transfer = direction == TransferDirection::RemoteTransfer;
        let request_tx = if is_local_only {
            None
        } else {
            self.session_source
                .session_request_tx(command.tab_id, command.session_epoch)
        };
        let destination_request_tx = if is_remote_transfer {
            command.destination_remote.as_ref().and_then(|target| {
                self.session_source
                    .session_request_tx(target.tab_id, target.session_epoch)
            })
        } else {
            None
        };
        let transfer_connection_rx = request_tx.as_ref().and_then(|request_tx| {
            let (responder, response) = oneshot::channel();
            request_tx
                .try_send(RemoteSessionRequest::AcquireTransferConnection { responder })
                .ok()
                .map(|()| response)
        });
        let destination_connection_rx = destination_request_tx.as_ref().and_then(|request_tx| {
            let (responder, response) = oneshot::channel();
            request_tx
                .try_send(RemoteSessionRequest::AcquireTransferConnection { responder })
                .ok()
                .map(|()| response)
        });
        let plan_id = TransferPlanId(self.next_plan_id);
        self.next_plan_id += 1;
        let root_job_id = TransferId(self.next_transfer_id.fetch_add(1, Ordering::Relaxed));
        let planning_cancel = CancellationToken::new();
        let (plan, root_job) =
            new_plan(&command, plan_id, root_job_id, Timestamp(SystemTime::now()));
        if let Err(error) = self
            .event_tx
            .send_async(AppEvent::TransferPlanStarted(Box::new(
                TransferPlanSnapshot {
                    plan,
                    root_job: root_job.clone(),
                },
            )))
            .await
        {
            warn!(error = %error, plan_id = plan_id.0, "transfer plan started event dropped");
            return;
        }
        self.planning_plans.insert(
            plan_id,
            PlanningPlan {
                root_job_id,
                cancel: planning_cancel.clone(),
                paused: false,
                cancelled_children: HashSet::new(),
                retry_command: command.clone(),
            },
        );

        if !spawn_planning {
            return;
        }
        let event_tx = self.event_tx.clone();
        let next_transfer_id = self.next_transfer_id.clone();
        let cancel_after_task = planning_cancel.clone();
        let planning_task = match direction {
            TransferDirection::Upload => tokio::task::spawn_blocking(move || {
                plan_local_upload(
                    command,
                    plan_id,
                    root_job,
                    next_transfer_id,
                    event_tx,
                    planning_cancel,
                )
            }),
            TransferDirection::LocalCopy => tokio::task::spawn_blocking(move || {
                plan_local_copy(
                    command,
                    plan_id,
                    root_job,
                    next_transfer_id,
                    event_tx,
                    planning_cancel,
                )
            }),
            TransferDirection::Download | TransferDirection::RemoteTransfer => {
                let has_destination_session =
                    !is_remote_transfer || destination_request_tx.is_some();
                tokio::spawn(async move {
                    if !has_destination_session {
                        emit_remote_transfer_preparation_failed(
                            &event_tx,
                            plan_id,
                            "The destination session is no longer available. Reconnect and try again.",
                        )
                        .await;
                        return None;
                    }
                    let Some(request_tx) = request_tx else {
                        if is_remote_transfer {
                            emit_remote_transfer_preparation_failed(
                                &event_tx,
                                plan_id,
                                "The source session is no longer available. Reconnect and try again.",
                            )
                            .await;
                        } else {
                            emit_download_preparation_failed(&event_tx, plan_id).await;
                        }
                        return None;
                    };
                    let (responder, response) = oneshot::channel();
                    if request_tx
                        .send_async(RemoteSessionRequest::PlanRemoteDownload {
                            command: Box::new(command),
                            plan_id,
                            created_at: root_job.created_at,
                            next_transfer_id,
                            cancel: planning_cancel,
                            responder,
                        })
                        .await
                        .is_err()
                    {
                        if is_remote_transfer {
                            emit_remote_transfer_preparation_failed(
                                &event_tx,
                                plan_id,
                                "The source session is no longer available. Reconnect and try again.",
                            )
                            .await;
                        } else {
                            emit_download_preparation_failed(&event_tx, plan_id).await;
                        }
                        return None;
                    }
                    response.await.ok().flatten()
                })
            }
        };

        self.spawn_planning_task(plan_id, async move {
            let outcome = match planning_task.await {
                Ok(Some(jobs)) => {
                    if cancel_after_task.is_cancelled() {
                        PlanningOutcome::Cancelled
                    } else if is_local_only {
                        PlanningOutcome::Ready {
                            target: TransferTarget::LocalOnly,
                            jobs,
                        }
                    } else if is_remote_transfer {
                        match (transfer_connection_rx, destination_connection_rx) {
                            (Some(source_rx), Some(destination_rx)) => {
                                tokio::select! {
                                    _ = cancel_after_task.cancelled() => PlanningOutcome::Cancelled,
                                    res = async { tokio::join!(source_rx, destination_rx) } => {
                                        match res {
                                            (Ok(source), Ok(destination)) => PlanningOutcome::Ready {
                                                target: TransferTarget::DualRemote {
                                                    source,
                                                    destination,
                                                },
                                                jobs,
                                            },
                                            _ => PlanningOutcome::HandoffFailed {
                                                jobs,
                                                error: transfer_handoff_error(
                                                    "One or both remote connections closed. Reconnect and try again.",
                                                ),
                                            },
                                        }
                                    }
                                }
                            }
                            _ => PlanningOutcome::HandoffFailed {
                                jobs,
                                error: transfer_handoff_error(
                                    "One or both remote sessions have no transfer channel.",
                                ),
                            },
                        }
                    } else if let Some(connection_rx) = transfer_connection_rx {
                        tokio::select! {
                            _ = cancel_after_task.cancelled() => PlanningOutcome::Cancelled,
                            res = connection_rx => match res {
                                Ok(connection) => PlanningOutcome::Ready {
                                    target: TransferTarget::Remote(connection),
                                    jobs,
                                },
                                Err(_) => PlanningOutcome::HandoffFailed {
                                    jobs,
                                    error: transfer_handoff_error(
                                        "The connection closed. Reconnect and try again.",
                                    ),
                                },
                            }
                        }
                    } else {
                        PlanningOutcome::HandoffFailed {
                            jobs,
                            error: transfer_handoff_error(
                                "The connected session has no transfer channel.",
                            ),
                        }
                    }
                }
                _ => {
                    if cancel_after_task.is_cancelled() {
                        PlanningOutcome::Cancelled
                    } else {
                        PlanningOutcome::Failed
                    }
                }
            };
            PlanningFinished { plan_id, outcome }
        });
    }

    async fn handle_planning_finished(&mut self, finished: PlanningFinished) {
        let Some(planning) = self.planning_plans.remove(&finished.plan_id) else {
            return;
        };
        let plan_id = finished.plan_id;
        if planning.paused {
            self.paused_plans
                .entry(plan_id)
                .or_default()
                .planning_command = Some(planning.retry_command);
            return;
        }
        match finished.outcome {
            PlanningOutcome::Cancelled => {
                emit_plan_cancelled(&self.event_tx, plan_id).await;
            }
            PlanningOutcome::Failed => {
                if planning.cancel.is_cancelled() {
                    emit_plan_cancelled(&self.event_tx, plan_id).await;
                } else {
                    self.planning_retries
                        .insert(planning.root_job_id, planning.retry_command);
                }
            }
            PlanningOutcome::HandoffFailed { jobs, error } => {
                if planning.cancel.is_cancelled() {
                    emit_plan_cancelled(&self.event_tx, plan_id).await;
                } else {
                    fail_planned_jobs(&self.event_tx, jobs, error).await;
                }
            }
            PlanningOutcome::Ready { target, jobs } => {
                if planning.cancel.is_cancelled() {
                    emit_plan_cancelled(&self.event_tx, plan_id).await;
                } else {
                    self.enqueue(
                        target,
                        plan_id,
                        jobs,
                        true,
                        Some(planning.root_job_id),
                        &planning.cancelled_children,
                    )
                    .await;
                }
            }
        }
    }

    async fn enqueue(
        &mut self,
        target: TransferTarget,
        plan_id: TransferPlanId,
        jobs: Vec<TransferJob>,
        record_root: bool,
        cancel_root_job_id: Option<TransferId>,
        cancelled_children: &HashSet<TransferId>,
    ) {
        if let Some(job) = jobs.first()
            && let Ok(mut policies) = self.plan_policies.lock()
        {
            policies
                .entry(plan_id)
                .or_insert_with(|| job.conflict_policy.clone());
        }
        // A retried single job must never be mistaken for the plan root: the
        // root mapping survives the plan's lifetime for exactly this reason.
        if record_root && let Some(root_job) = jobs.first() {
            self.plan_root_jobs.entry(plan_id).or_insert(root_job.id);
            if let TransferEndpoint::Local(destination) = &root_job.destination {
                let facts = self.plan_facts.entry(plan_id).or_default();
                facts.set_destination_root(destination.clone());
            }
        }
        if let Some(cancel_root_job_id) = cancel_root_job_id
            && !jobs.is_empty()
        {
            self.plan_cancel_roots
                .entry(plan_id)
                .or_insert(cancel_root_job_id);
        }
        let mut skipped = Vec::new();
        for job in jobs {
            if cancelled_children.contains(&job.id) {
                skipped.push(job.id);
                continue;
            }
            self.push_pending(QueuedTransfer {
                target: target.clone(),
                plan_id,
                job,
                backoff_retries: 0,
            });
        }
        let skipped_any = !skipped.is_empty();
        for transfer_id in skipped {
            if let Err(error) = self
                .event_tx
                .send_async(AppEvent::TransferSkipped { transfer_id })
                .await
            {
                warn!(error = %error, "pre-enqueue transfer cancellation event dropped");
            }
        }
        if skipped_any {
            self.cleanup_plan_if_idle(plan_id);
        }
    }

    /// The plan a synthetic planning root job belongs to, if this manager
    /// already knows the plan.
    ///
    /// A synthetic root only shows a cancel control while its plan row still
    /// reads "Preparing…", so a cancel aimed at it means "cancel the plan".
    /// Child file jobs (including `jobs[0]`) are not in `plan_cancel_roots`,
    /// so cancelling a single child only cancels that child.
    fn plan_of_root(&self, transfer_id: TransferId) -> Option<TransferPlanId> {
        self.plan_cancel_roots
            .iter()
            .find(|(_, root_id)| **root_id == transfer_id)
            .map(|(plan_id, _)| *plan_id)
    }

    /// Cancel every job this plan owns right now, whether queued or running.
    ///
    /// Used when a cancel landed during the planning→enqueue handoff, or when
    /// the user cancelled a plan root. Cancelling only the root would let the
    /// remaining children finish and report a completed plan after the user
    /// asked to cancel it.
    ///
    /// The `TransferPlanCancelled` event is safe to send even late: the store
    /// only marks jobs that have not already reached a terminal state, so a
    /// cancel that loses the race with completion cannot rewrite finished
    /// work.
    async fn cancel_plan(&mut self, plan_id: TransferPlanId) {
        let cancelled_pending: Vec<TransferId> = self
            .pending
            .iter()
            .filter(|queued| queued.plan_id == plan_id)
            .map(|queued| queued.job.id)
            .collect();
        self.retain_pending_not_plan(plan_id);
        let cancelled_running: Vec<TransferId> = self
            .running
            .iter()
            .filter(|(_, running)| running.plan_id == plan_id)
            .map(|(transfer_id, _)| *transfer_id)
            .collect();
        for transfer_id in &cancelled_running {
            if let Some(running) = self.running.get(transfer_id) {
                running
                    .stop_reason
                    .store(STOP_REASON_CANCEL, Ordering::Release);
                running.cancel.cancel();
            }
        }
        let cancelled_paused = self.paused_plans.remove(&plan_id);
        if let Some(paused) = &cancelled_paused {
            for job in &paused.jobs {
                self.resume_checkpoints.remove(&job.job.id);
            }
        }
        let interrupted = !cancelled_pending.is_empty()
            || !cancelled_running.is_empty()
            || cancelled_paused.is_some();
        if !interrupted {
            return;
        }
        if let Some(paused) = cancelled_paused {
            for entry in paused.jobs {
                if let Some(checkpoint) = entry.checkpoint {
                    self.cleanup_paused_checkpoint(
                        &entry.target,
                        entry.job.direction,
                        entry.job.id,
                        checkpoint,
                    )
                    .await;
                }
            }
        }
        // One plan-level event covers every job the store already knows
        // about; it also must be applied before any per-job terminal event,
        // otherwise the store can finalize the plan as `Completed` from the
        // last child transition and then refuse the cancellation.
        if let Err(error) = self
            .event_tx
            .send_async(AppEvent::TransferPlanCancelled { plan_id })
            .await
        {
            warn!(error = %error, "plan cancellation event dropped");
        }
        self.plan_root_jobs.remove(&plan_id);
        self.plan_cancel_roots.remove(&plan_id);
        self.plan_children_started.remove(&plan_id);
        self.plan_facts.remove(&plan_id);
        self.cleanup_plan_if_idle(plan_id);
    }

    async fn pause_plan(&mut self, plan_id: TransferPlanId) {
        if let Some(planning) = self.planning_plans.get_mut(&plan_id) {
            if !planning.paused {
                planning.paused = true;
                planning.cancel.cancel();
                if let Err(error) = self
                    .event_tx
                    .send_async(AppEvent::TransferPlanPaused { plan_id })
                    .await
                {
                    warn!(error = %error, "plan pause event dropped");
                }
            }
            return;
        }

        let mut moved_pending = Vec::new();
        let mut kept_pending = VecDeque::with_capacity(self.pending.len());
        while let Some(queued) = self.pending.pop_front() {
            if queued.plan_id == plan_id {
                self.pending_roots.remove(&queued.job.id);
                let checkpoint = self.resume_checkpoints.remove(&queued.job.id);
                moved_pending.push(PausedJob {
                    target: retry_connection_from_target(&queued.target),
                    job: queued.job,
                    checkpoint,
                });
            } else {
                kept_pending.push_back(queued);
            }
        }
        self.pending = kept_pending;
        self.pending_per_plan.remove(&plan_id);

        let running_ids: Vec<TransferId> = self
            .running
            .iter()
            .filter(|(_, running)| running.plan_id == plan_id)
            .map(|(transfer_id, _)| *transfer_id)
            .collect();
        for transfer_id in &running_ids {
            if let Some(running) = self.running.get(transfer_id) {
                running
                    .stop_reason
                    .store(STOP_REASON_PAUSE, Ordering::Release);
                running.cancel.cancel();
            }
        }

        // Immediately release all idle transfer channels for this plan so paused
        // plans never hold SSH server `MaxSessions` slots idle.
        self.idle_sessions.remove(&plan_id);

        if moved_pending.is_empty() && running_ids.is_empty() {
            return;
        }

        let entry = self.paused_plans.entry(plan_id).or_default();
        entry.jobs.extend(moved_pending);
        if let Err(error) = self
            .event_tx
            .send_async(AppEvent::TransferPlanPaused { plan_id })
            .await
        {
            warn!(error = %error, "plan pause event dropped");
        }
    }

    async fn resume_plan(&mut self, plan_id: TransferPlanId, spawn_planning: bool) {
        let Some(paused) = self.paused_plans.remove(&plan_id) else {
            return;
        };
        if let Some(command) = paused.planning_command {
            if let Err(error) = self
                .event_tx
                .send_async(AppEvent::TransferPlanResumed { plan_id })
                .await
            {
                warn!(error = %error, "plan resume event dropped");
            }
            self.start_transfer(command, spawn_planning).await;
            return;
        }
        if paused.jobs.is_empty() {
            self.paused_plans.insert(plan_id, paused);
            return;
        }

        let mut resolved_jobs = Vec::with_capacity(paused.jobs.len());
        let mut unresolved_job_id = None;
        for entry in &paused.jobs {
            if let Some(target) = self.resolve_retry_connection(&entry.target) {
                resolved_jobs.push((target, entry.job.clone(), entry.checkpoint.clone()));
            } else {
                unresolved_job_id.get_or_insert(entry.job.id);
            }
        }

        if let Some(transfer_id) = unresolved_job_id {
            // PlanResumed resets every paused job in core. Resume atomically so
            // resolved jobs and their checkpoints are never dropped or desynced.
            self.paused_plans.insert(plan_id, paused);
            let warning = AppEvent::TransferWarning(macsftp_core::TransferWarning::new(
                transfer_id,
                ErrorCode::ChannelClosed,
                "Reconnect before resuming",
            ));
            if let Err(error) = self.event_tx.send_async(warning).await {
                warn!(error = %error, "paused resume warning event dropped");
            }
            return;
        }

        if let Err(error) = self
            .event_tx
            .send_async(AppEvent::TransferPlanResumed { plan_id })
            .await
        {
            warn!(error = %error, "plan resume event dropped");
            self.paused_plans.insert(plan_id, paused);
            return;
        }

        for (target, job, checkpoint) in resolved_jobs {
            if let Some(cp) = checkpoint {
                self.resume_checkpoints.insert(job.id, cp);
            }
            self.push_pending(QueuedTransfer {
                target,
                plan_id,
                job,
                backoff_retries: 0,
            });
        }
    }

    fn resolve_retry_connection(&self, target: &RetryConnection) -> Option<TransferTarget> {
        match target {
            RetryConnection::LocalOnly => Some(TransferTarget::LocalOnly),
            RetryConnection::Remote {
                connection_key,
                connection,
            } => connection
                .upgrade()
                .filter(|connection| !connection.connection_lost.is_cancelled())
                .or_else(|| self.connection_manager.connected(connection_key))
                .map(TransferTarget::Remote),
            RetryConnection::DualRemote {
                source_key,
                source,
                destination_key,
                destination,
            } => {
                let resolved_source = source
                    .upgrade()
                    .filter(|connection| !connection.connection_lost.is_cancelled())
                    .or_else(|| self.connection_manager.connected(source_key))?;
                let resolved_destination = destination
                    .upgrade()
                    .filter(|connection| !connection.connection_lost.is_cancelled())
                    .or_else(|| self.connection_manager.connected(destination_key))?;
                Some(TransferTarget::DualRemote {
                    source: resolved_source,
                    destination: resolved_destination,
                })
            }
        }
    }

    async fn cleanup_paused_checkpoint(
        &self,
        target: &RetryConnection,
        direction: TransferDirection,
        transfer_id: TransferId,
        checkpoint: ResumeCheckpoint,
    ) {
        match direction {
            TransferDirection::Download | TransferDirection::LocalCopy => {
                cleanup_paused_local_part(&checkpoint.part_path, transfer_id, &self.event_tx).await;
            }
            TransferDirection::Upload => {
                if let RetryConnection::Remote {
                    connection_key,
                    connection,
                } = target
                    && let Some(conn) = connection
                        .upgrade()
                        .filter(|c| !c.connection_lost.is_cancelled())
                        .or_else(|| self.connection_manager.connected(connection_key))
                {
                    cleanup_paused_remote_part(
                        &conn,
                        &checkpoint.part_path,
                        transfer_id,
                        &self.event_tx,
                    )
                    .await;
                }
            }
            TransferDirection::RemoteTransfer => {
                if let RetryConnection::DualRemote {
                    destination_key,
                    destination,
                    ..
                } = target
                    && let Some(conn) = destination
                        .upgrade()
                        .filter(|c| !c.connection_lost.is_cancelled())
                        .or_else(|| self.connection_manager.connected(destination_key))
                {
                    cleanup_paused_remote_part(
                        &conn,
                        &checkpoint.part_path,
                        transfer_id,
                        &self.event_tx,
                    )
                    .await;
                }
            }
        }
    }

    fn handle_completed(&mut self, completed: CompletedTransfer) {
        let completed_plan_id = self.running.remove(&completed.transfer_id).map(|running| {
            if let Some(count) = self.running_per_plan.get_mut(&running.plan_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.running_per_plan.remove(&running.plan_id);
                }
            }
            running.plan_id
        });
        if let Some(route) = completed.retry_route {
            self.retry_routes.insert(completed.transfer_id, route);
        } else {
            self.retry_routes.remove(&completed.transfer_id);
        }
        if let (Some(plan_id), Some(_cap)) = (completed_plan_id, completed.trimmed_channel_cap) {
            // Drop cached idle sessions from the failed concurrent wave so
            // re-queued jobs open fresh channels under the lower cap.
            self.idle_sessions.remove(&plan_id);
        }
        if let Some(queued) = completed.auto_requeue {
            self.push_pending(queued);
        }
        if let (Some(plan_id), Some((old_root, new_root))) =
            (completed_plan_id, completed.renamed_root)
        {
            self.rewrite_pending_plan_destinations(plan_id, &old_root, &new_root);
        }
        if let (Some(plan_id), Some(paused_job)) = (completed_plan_id, completed.paused_job) {
            if let Some(paused) = self.paused_plans.get_mut(&plan_id) {
                paused.jobs.push(paused_job);
            } else if let Some(checkpoint) = paused_job.checkpoint {
                // The plan was cancelled while this paused worker was draining:
                // clean up its retained `.macsftp-part-*` file immediately.
                let event_tx = self.event_tx.clone();
                let direction = paused_job.job.direction;
                let transfer_id = paused_job.job.id;
                let target = paused_job.target;
                let connection_manager = self.connection_manager.clone();
                std::mem::drop(tokio::spawn(async move {
                    match direction {
                        TransferDirection::Download | TransferDirection::LocalCopy => {
                            cleanup_paused_local_part(
                                &checkpoint.part_path,
                                transfer_id,
                                &event_tx,
                            )
                            .await;
                        }
                        TransferDirection::Upload => {
                            if let RetryConnection::Remote {
                                connection_key,
                                connection,
                            } = target
                                && let Some(conn) = connection
                                    .upgrade()
                                    .filter(|c| !c.connection_lost.is_cancelled())
                                    .or_else(|| connection_manager.connected(&connection_key))
                            {
                                cleanup_paused_remote_part(
                                    &conn,
                                    &checkpoint.part_path,
                                    transfer_id,
                                    &event_tx,
                                )
                                .await;
                            }
                        }
                        TransferDirection::RemoteTransfer => {
                            if let RetryConnection::DualRemote {
                                destination_key,
                                destination,
                                ..
                            } = target
                                && let Some(conn) = destination
                                    .upgrade()
                                    .filter(|c| !c.connection_lost.is_cancelled())
                                    .or_else(|| connection_manager.connected(&destination_key))
                            {
                                cleanup_paused_remote_part(
                                    &conn,
                                    &checkpoint.part_path,
                                    transfer_id,
                                    &event_tx,
                                )
                                .await;
                            }
                        }
                    }
                }));
            }
        }
        if let Some(plan_id) = completed_plan_id {
            if !self.paused_plans.contains_key(&plan_id) {
                for session in completed.reusable_sessions {
                    self.return_idle_session(plan_id, session);
                }
            }
            self.cleanup_plan_if_idle(plan_id);
        }
    }

    fn rewrite_pending_plan_destinations(
        &mut self,
        plan_id: TransferPlanId,
        old_root: &TransferEndpoint,
        new_root: &TransferEndpoint,
    ) {
        for queued in &mut self.pending {
            if queued.plan_id != plan_id {
                continue;
            }
            if let Some(rewritten) =
                rewrite_destination_prefix(&queued.job.destination, old_root, new_root)
            {
                queued.job.destination = rewritten;
            }
        }
    }

    /// Takes a session the plan has finished with, if one matches the job's
    /// direction and physical connection. Sessions are direction-specific:
    /// uploads run on the high-level SFTP session and downloads on the
    /// pipelined raw one.
    fn take_idle_session(
        &mut self,
        plan_id: TransferPlanId,
        direction: TransferDirection,
        connection: &Arc<SharedConnection>,
    ) -> Option<PooledTransferSession> {
        let sessions = self.idle_sessions.get_mut(&plan_id)?;
        let position = sessions.iter().position(|session| {
            session.direction() == direction && Arc::ptr_eq(session.connection(), connection)
        })?;
        let session = sessions.remove(position);
        if sessions.is_empty() {
            self.idle_sessions.remove(&plan_id);
        }
        Some(session)
    }

    fn has_idle_session(
        &self,
        plan_id: TransferPlanId,
        direction: TransferDirection,
        connection: &Arc<SharedConnection>,
    ) -> bool {
        self.idle_sessions.get(&plan_id).is_some_and(|sessions| {
            sessions.iter().any(|session| {
                session.direction() == direction && Arc::ptr_eq(session.connection(), connection)
            })
        })
    }

    fn return_idle_session(&mut self, plan_id: TransferPlanId, session: PooledTransferSession) {
        let sessions = self.idle_sessions.entry(plan_id).or_default();
        let direction = session.direction();
        let same_direction_count = sessions
            .iter()
            .filter(|existing| existing.direction() == direction)
            .count();
        if same_direction_count < MAX_IDLE_SESSIONS_PER_PLAN {
            sessions.push(session);
        }
    }

    pub(crate) fn push_pending(&mut self, queued: QueuedTransfer) {
        *self.pending_per_plan.entry(queued.plan_id).or_insert(0) += 1;
        if self.plan_root_jobs.get(&queued.plan_id) == Some(&queued.job.id) {
            self.pending_roots.insert(queued.job.id);
        }
        self.pending.push_back(queued);
    }

    pub(crate) fn remove_pending(&mut self, position: usize) -> Option<QueuedTransfer> {
        let queued = self.pending.remove(position)?;
        if let Some(count) = self.pending_per_plan.get_mut(&queued.plan_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.pending_per_plan.remove(&queued.plan_id);
            }
        }
        self.pending_roots.remove(&queued.job.id);
        Some(queued)
    }

    #[cfg(test)]
    pub(crate) fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_per_plan.clear();
        self.pending_roots.clear();
    }

    fn retain_pending_not_plan(&mut self, plan_id: TransferPlanId) {
        self.pending.retain(|queued| queued.plan_id != plan_id);
        self.pending_per_plan.remove(&plan_id);
        if let Some(root_id) = self.plan_root_jobs.get(&plan_id) {
            self.pending_roots.remove(root_id);
        }
    }

    fn cleanup_plan_if_idle(&mut self, plan_id: TransferPlanId) {
        let has_pending = self.pending_per_plan.contains_key(&plan_id);
        let has_running = self.running_per_plan.contains_key(&plan_id);
        let has_paused = self.paused_plans.contains_key(&plan_id);
        let has_retry = if has_pending || has_running || has_paused {
            false
        } else {
            self.retry_routes
                .values()
                .any(|route| route.plan_id == plan_id)
        };
        if !has_pending && !has_running {
            // Idle transfer sessions hold open server-side SSH channels and are
            // only worth keeping while the plan still has active or queued jobs.
            self.idle_sessions.remove(&plan_id);
        }
        if !has_pending
            && !has_running
            && !has_paused
            && !has_retry
            && let Ok(mut policies) = self.plan_policies.lock()
        {
            policies.remove(&plan_id);
        }
        if !has_pending && !has_running && !has_paused && !has_retry {
            self.plan_root_jobs.remove(&plan_id);
            self.plan_cancel_roots.remove(&plan_id);
            self.plan_children_started.remove(&plan_id);
            self.plan_facts.remove(&plan_id);
        }
    }

    fn queued_channel_budget(&self, queued: &QueuedTransfer) -> TransferChannelBudget {
        match &queued.target {
            TransferTarget::LocalOnly => TransferChannelBudget::Ready,
            TransferTarget::Remote(connection) => {
                let reusable = usize::from(self.has_idle_session(
                    queued.plan_id,
                    queued.job.direction,
                    connection,
                ));
                connection.transfer_channel_budget(1, reusable)
            }
            TransferTarget::DualRemote {
                source,
                destination,
            } => {
                let src_reusable = usize::from(self.has_idle_session(
                    queued.plan_id,
                    TransferDirection::Download,
                    source,
                ));
                let dst_reusable = usize::from(self.has_idle_session(
                    queued.plan_id,
                    TransferDirection::Upload,
                    destination,
                ));
                if Arc::ptr_eq(source, destination) {
                    source.transfer_channel_budget(2, src_reusable + dst_reusable)
                } else {
                    match (
                        source.transfer_channel_budget(1, src_reusable),
                        destination.transfer_channel_budget(1, dst_reusable),
                    ) {
                        (TransferChannelBudget::ExceedsCeiling, _)
                        | (_, TransferChannelBudget::ExceedsCeiling) => {
                            TransferChannelBudget::ExceedsCeiling
                        }
                        (TransferChannelBudget::Ready, TransferChannelBudget::Ready) => {
                            TransferChannelBudget::Ready
                        }
                        _ => TransferChannelBudget::Wait,
                    }
                }
            }
        }
    }

    fn is_eligible_ignoring_channel_budget(&self, queued: &QueuedTransfer) -> bool {
        let running = self
            .running_per_plan
            .get(&queued.plan_id)
            .copied()
            .unwrap_or(0);
        if running >= MAX_CONCURRENT_PER_PLAN {
            return false;
        }
        if !matches!(
            queued.job.direction,
            TransferDirection::Download
                | TransferDirection::LocalCopy
                | TransferDirection::RemoteTransfer
        ) {
            return true;
        }
        let Some(root_id) = self.plan_root_jobs.get(&queued.plan_id) else {
            return running == 0;
        };
        if queued.job.id == *root_id {
            return running == 0;
        }
        let root_pending = self.pending_roots.contains(root_id);
        !root_pending && !self.running.contains_key(root_id)
    }

    /// Whether `queued` may start now. For downloads, the first job of a plan
    /// (the folder job) removes the destination tree and must run alone before
    /// any child. Upload folder jobs only create directories, so their plans
    /// keep normal intra-plan concurrency.
    fn is_eligible(&self, queued: &QueuedTransfer) -> bool {
        self.is_eligible_ignoring_channel_budget(queued)
            && self.queued_channel_budget(queued) == TransferChannelBudget::Ready
    }

    /// Evict one idle transfer session on a connection that is currently
    /// blocking an otherwise-eligible pending job from starting.
    ///
    /// Returns `true` if an idle session was dropped (freeing one channel slot).
    fn evict_blocking_idle_session(&mut self) -> bool {
        if self.pending.is_empty() || self.idle_sessions.is_empty() {
            return false;
        }
        let mut blocking_connections: Vec<(Arc<SharedConnection>, TransferPlanId)> = Vec::new();
        for queued in &self.pending {
            if !self.is_eligible_ignoring_channel_budget(queued) {
                continue;
            }
            if self.queued_channel_budget(queued) != TransferChannelBudget::Wait {
                continue;
            }
            match &queued.target {
                TransferTarget::LocalOnly => {}
                TransferTarget::Remote(connection) => {
                    if connection.channel_counts().idle_transfers > 0 {
                        blocking_connections.push((Arc::clone(connection), queued.plan_id));
                    }
                }
                TransferTarget::DualRemote {
                    source,
                    destination,
                } => {
                    if source.channel_counts().idle_transfers > 0 {
                        blocking_connections.push((Arc::clone(source), queued.plan_id));
                    }
                    if !Arc::ptr_eq(source, destination)
                        && destination.channel_counts().idle_transfers > 0
                    {
                        blocking_connections.push((Arc::clone(destination), queued.plan_id));
                    }
                }
            }
        }
        if blocking_connections.is_empty() {
            return false;
        }

        // First pass: prefer evicting an idle session owned by a different plan
        // than the waiting job so a plan's own reusable session is preserved
        // whenever another plan's idle session can be freed instead.
        for (connection, waiting_plan) in &blocking_connections {
            let candidate = self.idle_sessions.iter().find_map(|(&plan_id, sessions)| {
                if plan_id == *waiting_plan {
                    return None;
                }
                sessions
                    .iter()
                    .position(|session| Arc::ptr_eq(session.connection(), connection))
                    .map(|idx| (plan_id, idx))
            });
            if let Some((plan_id, idx)) = candidate {
                if let Some(sessions) = self.idle_sessions.get_mut(&plan_id) {
                    drop(sessions.remove(idx));
                    if sessions.is_empty() {
                        self.idle_sessions.remove(&plan_id);
                    }
                }
                return true;
            }
        }

        // Second pass: evict one excess idle session from any plan on the
        // blocking connection (e.g., when a plan holds multiple idle sessions
        // and a new browsing tab reduced available transfer headroom).
        for (connection, _) in &blocking_connections {
            let candidate = self.idle_sessions.iter().find_map(|(&plan_id, sessions)| {
                sessions
                    .iter()
                    .position(|session| Arc::ptr_eq(session.connection(), connection))
                    .map(|idx| (plan_id, idx))
            });
            if let Some((plan_id, idx)) = candidate {
                if let Some(sessions) = self.idle_sessions.get_mut(&plan_id) {
                    drop(sessions.remove(idx));
                    if sessions.is_empty() {
                        self.idle_sessions.remove(&plan_id);
                    }
                }
                return true;
            }
        }

        false
    }

    async fn fail_unsatisfiable_pending(&mut self) {
        let mut index = 0;
        while index < self.pending.len() {
            let exceeds = self.pending.get(index).is_some_and(|queued| {
                self.queued_channel_budget(queued) == TransferChannelBudget::ExceedsCeiling
            });
            if !exceeds {
                index += 1;
                continue;
            }
            let Some(queued) = self.remove_pending(index) else {
                break;
            };
            let transfer_id = queued.job.id;
            let plan_id = queued.plan_id;
            let (error, retry_target) = match &queued.target {
                TransferTarget::DualRemote {
                    source,
                    destination,
                } => (
                    UserFacingError::new(
                        ErrorCode::ChannelClosed,
                        "Server Channel Limit Reached",
                        "This server does not allow enough simultaneous SFTP channels for a remote-to-remote transfer alongside the open tabs. Close an extra tab on this server and try again.",
                    )
                    .with_retryable(true),
                    Some(RetryConnection::DualRemote {
                        source_key: source.connection_key.clone(),
                        source: Arc::downgrade(source),
                        destination_key: destination.connection_key.clone(),
                        destination: Arc::downgrade(destination),
                    }),
                ),
                TransferTarget::Remote(connection) => (
                    UserFacingError::new(
                        ErrorCode::ChannelClosed,
                        "Server Channel Limit Reached",
                        "This server does not allow another simultaneous SFTP channel alongside the open tabs. Close an extra tab on this server and try again.",
                    )
                    .with_retryable(true),
                    Some(RetryConnection::Remote {
                        connection_key: connection.connection_key.clone(),
                        connection: Arc::downgrade(connection),
                    }),
                ),
                TransferTarget::LocalOnly => continue,
            };
            if let Some(target) = retry_target {
                self.retry_routes.insert(
                    transfer_id,
                    RetryRoute {
                        target,
                        plan_id,
                        job: queued.job,
                    },
                );
            }
            if let Err(send_error) = self
                .event_tx
                .send_async(AppEvent::TransferFailed(TransferFailure {
                    transfer_id,
                    error,
                }))
                .await
            {
                warn!(error = %send_error, "channel-limit transfer failure event dropped");
            }
            self.cleanup_plan_if_idle(plan_id);
        }
    }

    /// Whether this job may clear its plan's destination before transferring.
    /// Only the plan root may, and only before any child of that plan started:
    /// a retried root must not delete output that already completed. Calling
    /// this for a non-root job records that the plan's tree is now in use.
    fn take_destination_clear_permission(
        &mut self,
        plan_id: TransferPlanId,
        transfer_id: TransferId,
    ) -> bool {
        let is_plan_root = self
            .plan_root_jobs
            .get(&plan_id)
            .is_some_and(|root_id| *root_id == transfer_id);
        let may_clear = is_plan_root && !self.plan_children_started.contains(&plan_id);
        if !is_plan_root {
            self.plan_children_started.insert(plan_id);
        }
        may_clear
    }

    fn next_queued_position(&self) -> Option<usize> {
        if self.pending.is_empty() {
            return None;
        }

        // Fast-path: find plans with remaining concurrency slots (< MAX_CONCURRENT_PER_PLAN)
        // and whether any plan is completely idle (0 running).
        let mut has_idle_plan = false;
        let mut admissible_plans = Vec::with_capacity(self.pending_per_plan.len());

        for &plan_id in self.pending_per_plan.keys() {
            let running = self.running_per_plan.get(&plan_id).copied().unwrap_or(0);
            if running == 0 {
                has_idle_plan = true;
            }
            if running < MAX_CONCURRENT_PER_PLAN {
                admissible_plans.push(plan_id);
            }
        }

        if admissible_plans.is_empty() {
            return None;
        }

        // Two phases keep planning fair: prefer a plan with nothing running,
        // then fill remaining slots up to the per-plan cap.
        if has_idle_plan {
            self.pending
                .iter()
                .position(|queued| {
                    admissible_plans.contains(&queued.plan_id)
                        && self
                            .running_per_plan
                            .get(&queued.plan_id)
                            .copied()
                            .unwrap_or(0)
                            == 0
                        && self.is_eligible(queued)
                })
                .or_else(|| {
                    self.pending.iter().position(|queued| {
                        admissible_plans.contains(&queued.plan_id) && self.is_eligible(queued)
                    })
                })
        } else {
            self.pending.iter().position(|queued| {
                admissible_plans.contains(&queued.plan_id) && self.is_eligible(queued)
            })
        }
    }

    async fn start_queued(&mut self) {
        self.fail_unsatisfiable_pending().await;
        while self.running.len() < MAX_CONCURRENT_TRANSFERS {
            let Some(position) = self.next_queued_position() else {
                if self.evict_blocking_idle_session() {
                    continue;
                }
                return;
            };
            let Some(queued) = self.remove_pending(position) else {
                return;
            };
            let mut job = queued.job;
            job.conflict_policy = self
                .plan_policies
                .lock()
                .ok()
                .and_then(|policies| policies.get(&queued.plan_id).cloned())
                .unwrap_or_else(|| job.conflict_policy.clone());

            let transfer_id = job.id;
            let may_clear_destination =
                self.take_destination_clear_permission(queued.plan_id, transfer_id);
            let cancel = CancellationToken::new();
            let stop_reason = Arc::new(AtomicU8::new(STOP_REASON_NONE));
            let resume_checkpoint = self.resume_checkpoints.remove(&transfer_id);
            let bandwidth = Arc::clone(&self.bandwidth);
            self.running.insert(
                transfer_id,
                RunningTransfer {
                    plan_id: queued.plan_id,
                    cancel: cancel.clone(),
                    stop_reason: Arc::clone(&stop_reason),
                },
            );
            *self.running_per_plan.entry(queued.plan_id).or_insert(0) += 1;
            let event_tx = self.event_tx.clone();
            let conflict_context = TransferConflictContext {
                waiters: self.conflict_waiters.clone(),
                next_id: self.next_conflict_id.clone(),
                plan_policies: self.plan_policies.clone(),
            };
            let retry_job = job.clone();
            let backoff_retries = queued.backoff_retries;
            let plan_id = queued.plan_id;
            let facts = self.plan_facts.entry(plan_id).or_default().clone();
            match queued.target {
                TransferTarget::LocalOnly => {
                    self.spawn_transfer_task(transfer_id, async move {
                        let outcome = run_local_copy_job(
                            job,
                            plan_id,
                            event_tx.clone(),
                            cancel.clone(),
                            Arc::clone(&stop_reason),
                            conflict_context,
                            facts,
                            may_clear_destination,
                            resume_checkpoint,
                        )
                        .await;
                        match outcome {
                            TransferJobOutcome::Failed { error } => {
                                let retryable = error.retryable;
                                if let Err(send_error) = event_tx
                                    .send_async(AppEvent::TransferFailed(TransferFailure {
                                        transfer_id,
                                        error,
                                    }))
                                    .await
                                {
                                    warn!(error = %send_error, "local copy failure event dropped");
                                }
                                CompletedTransfer {
                                    transfer_id,
                                    retry_route: retryable.then_some(RetryRoute {
                                        target: RetryConnection::LocalOnly,
                                        plan_id,
                                        job: retry_job,
                                    }),
                                    auto_requeue: None,
                                    trimmed_channel_cap: None,
                                    reusable_sessions: Vec::new(),
                                    renamed_root: None,
                                    paused_job: None,
                                }
                            }
                            TransferJobOutcome::Completed { renamed_root } => CompletedTransfer {
                                transfer_id,
                                retry_route: None,
                                auto_requeue: None,
                                trimmed_channel_cap: None,
                                reusable_sessions: Vec::new(),
                                renamed_root,
                                paused_job: None,
                            },
                            TransferJobOutcome::Paused { checkpoint, .. } => CompletedTransfer {
                                transfer_id,
                                retry_route: None,
                                auto_requeue: None,
                                trimmed_channel_cap: None,
                                reusable_sessions: Vec::new(),
                                renamed_root: None,
                                paused_job: Some(PausedJob {
                                    target: RetryConnection::LocalOnly,
                                    job: retry_job,
                                    checkpoint,
                                }),
                            },
                            TransferJobOutcome::Skipped { .. } => CompletedTransfer {
                                transfer_id,
                                retry_route: None,
                                auto_requeue: None,
                                trimmed_channel_cap: None,
                                reusable_sessions: Vec::new(),
                                renamed_root: None,
                                paused_job: None,
                            },
                        }
                    });
                }
                TransferTarget::Remote(connection) => {
                    let connection_key = connection.host_port_string.clone();
                    let retry_connection = connection.clone();
                    let (idle_session, active_at_start, channel_lease) = match self
                        .take_idle_session(plan_id, job.direction, &connection)
                    {
                        Some(pooled) => {
                            let (active_at_start, lease) = pooled.lease.into_active();
                            (Some(pooled.slot), active_at_start, lease)
                        }
                        None => {
                            let (active_at_start, lease) = connection.reserve_transfer_channel();
                            (None, active_at_start, lease)
                        }
                    };
                    self.spawn_transfer_task(transfer_id, async move {
                        // Opening a transfer channel costs several round trips (channel
                        // open, subsystem, SFTP init, limits). Awaiting it here would
                        // serialize every start behind the previous one and cap
                        // small-file throughput at roughly one file per setup latency,
                        // so a job only opens a session when the plan has none idle
                        // and reports the failure through the same completion path as
                        // a job.
                        let transfer_session = match idle_session {
                            Some(session) => session,
                            None => match open_transfer_session(
                                &connection.handle,
                                job.direction,
                                &cancel,
                            )
                            .await
                            {
                                Ok((session, single_channel_only)) => {
                                    if single_channel_only {
                                        connection.cap_transfer_concurrency(
                                            crate::pool::MIN_CHANNELS_PER_CONNECTION,
                                        );
                                    }
                                    Arc::new(TransferSessionSlot::with_facts(session, facts))
                                }
                                Err(error) if error.code == ErrorCode::Cancelled => {
                                    std::mem::drop(channel_lease);
                                    if is_pause_requested(&stop_reason) {
                                        if let Err(error) = event_tx
                                            .send_async(AppEvent::TransferPaused {
                                                transfer_id,
                                                bytes_done: resume_checkpoint
                                                    .as_ref()
                                                    .map_or(0, |cp| cp.committed_offset),
                                                bytes_total: resume_checkpoint
                                                    .as_ref()
                                                    .map(|cp| cp.source_size),
                                            })
                                            .await
                                        {
                                            warn!(error = %error, "transfer pause event dropped");
                                        }
                                        return CompletedTransfer {
                                            transfer_id,
                                            retry_route: None,
                                            auto_requeue: None,
                                            trimmed_channel_cap: None,
                                            reusable_sessions: Vec::new(),
                                            renamed_root: None,
                                            paused_job: Some(PausedJob {
                                                target: RetryConnection::Remote {
                                                    connection_key: retry_connection
                                                        .connection_key
                                                        .clone(),
                                                    connection: Arc::downgrade(&retry_connection),
                                                },
                                                job: retry_job,
                                                checkpoint: resume_checkpoint,
                                            }),
                                        };
                                    }
                                    if let Err(send_error) = event_tx
                                        .send_async(AppEvent::TransferSkipped { transfer_id })
                                        .await
                                    {
                                        warn!(
                                            error = %send_error,
                                            "cancelled transfer open event dropped"
                                        );
                                    }
                                    return CompletedTransfer {
                                        transfer_id,
                                        retry_route: None,
                                        auto_requeue: None,
                                        trimmed_channel_cap: None,
                                        reusable_sessions: Vec::new(),
                                        renamed_root: None,
                                        paused_job: None,
                                    };
                                }
                                Err(error) => {
                                    std::mem::drop(channel_lease);
                                    return finish_failed_transfer(
                                        &event_tx,
                                        &retry_connection,
                                        plan_id,
                                        retry_job,
                                        backoff_retries,
                                        active_at_start,
                                        cancel.is_cancelled(),
                                        error,
                                    )
                                    .await;
                                }
                            },
                        };
                        let outcome = run_transfer_job(
                            transfer_session.clone(),
                            job,
                            plan_id,
                            event_tx.clone(),
                            cancel.clone(),
                            Arc::clone(&stop_reason),
                            resume_checkpoint,
                            Arc::clone(&bandwidth),
                            conflict_context,
                            connection_key,
                            may_clear_destination,
                        )
                        .await;
                        match outcome {
                            TransferJobOutcome::Failed { error } => {
                                std::mem::drop(transfer_session);
                                std::mem::drop(channel_lease);
                                finish_failed_transfer(
                                    &event_tx,
                                    &retry_connection,
                                    plan_id,
                                    retry_job,
                                    backoff_retries,
                                    active_at_start,
                                    cancel.is_cancelled(),
                                    error,
                                )
                                .await
                            }
                            TransferJobOutcome::Completed { renamed_root } => {
                                connection.record_transfer_success();
                                let pooled = PooledTransferSession::new(
                                    transfer_session,
                                    channel_lease.into_idle(),
                                );
                                CompletedTransfer {
                                    transfer_id,
                                    retry_route: None,
                                    auto_requeue: None,
                                    trimmed_channel_cap: None,
                                    reusable_sessions: vec![pooled],
                                    renamed_root,
                                    paused_job: None,
                                }
                            }
                            TransferJobOutcome::Paused { checkpoint, .. } => {
                                // Drop session and channel lease immediately so paused transfers
                                // release SSH server `MaxSessions` slots right away (ADR-0009).
                                std::mem::drop(transfer_session);
                                std::mem::drop(channel_lease);
                                CompletedTransfer {
                                    transfer_id,
                                    retry_route: None,
                                    auto_requeue: None,
                                    trimmed_channel_cap: None,
                                    reusable_sessions: Vec::new(),
                                    renamed_root: None,
                                    paused_job: Some(PausedJob {
                                        target: RetryConnection::Remote {
                                            connection_key: retry_connection.connection_key.clone(),
                                            connection: Arc::downgrade(&retry_connection),
                                        },
                                        job: retry_job,
                                        checkpoint,
                                    }),
                                }
                            }
                            TransferJobOutcome::Skipped { reusable_session } => {
                                let reusable_sessions = if reusable_session {
                                    vec![PooledTransferSession::new(
                                        transfer_session,
                                        channel_lease.into_idle(),
                                    )]
                                } else {
                                    std::mem::drop(transfer_session);
                                    std::mem::drop(channel_lease);
                                    Vec::new()
                                };
                                CompletedTransfer {
                                    transfer_id,
                                    retry_route: None,
                                    auto_requeue: None,
                                    trimmed_channel_cap: None,
                                    reusable_sessions,
                                    renamed_root: None,
                                    paused_job: None,
                                }
                            }
                        }
                    });
                }
                TransferTarget::DualRemote {
                    source,
                    destination,
                } => {
                    let same_connection = Arc::ptr_eq(&source, &destination);
                    let same_server =
                        same_connection || source.connection_key == destination.connection_key;
                    let dest_host_port = destination.host_port_string.clone();
                    let idle_source =
                        self.take_idle_session(plan_id, TransferDirection::Download, &source);
                    let idle_dest =
                        self.take_idle_session(plan_id, TransferDirection::Upload, &destination);
                    let (
                        idle_source_slot,
                        idle_dest_slot,
                        source_active_at_start,
                        dest_active_at_start,
                        source_lease,
                        dest_lease,
                    ) = if same_connection {
                        match (idle_source, idle_dest) {
                            (Some(src), Some(dst)) => {
                                let (src_active, src_lease) = src.lease.into_active();
                                let (dst_active, dst_lease) = dst.lease.into_active();
                                let active = src_active.max(dst_active);
                                (
                                    Some(src.slot),
                                    Some(dst.slot),
                                    active,
                                    active,
                                    src_lease,
                                    dst_lease,
                                )
                            }
                            (Some(src), None) => {
                                let (_, src_lease) = src.lease.into_active();
                                let (active, dst_lease) = source.reserve_transfer_channel();
                                (Some(src.slot), None, active, active, src_lease, dst_lease)
                            }
                            (None, Some(dst)) => {
                                let (_, dst_lease) = dst.lease.into_active();
                                let (active, src_lease) = source.reserve_transfer_channel();
                                (None, Some(dst.slot), active, active, src_lease, dst_lease)
                            }
                            (None, None) => {
                                let (active, src_lease, dst_lease) =
                                    source.reserve_transfer_channel_pair();
                                (None, None, active, active, src_lease, dst_lease)
                            }
                        }
                    } else {
                        let (src_slot, src_active, src_lease) = match idle_source {
                            Some(src) => {
                                let (active, lease) = src.lease.into_active();
                                (Some(src.slot), active, lease)
                            }
                            None => {
                                let (active, lease) = source.reserve_transfer_channel();
                                (None, active, lease)
                            }
                        };
                        let (dst_slot, dst_active, dst_lease) = match idle_dest {
                            Some(dst) => {
                                let (active, lease) = dst.lease.into_active();
                                (Some(dst.slot), active, lease)
                            }
                            None => {
                                let (active, lease) = destination.reserve_transfer_channel();
                                (None, active, lease)
                            }
                        };
                        (
                            src_slot, dst_slot, src_active, dst_active, src_lease, dst_lease,
                        )
                    };
                    self.spawn_transfer_task(transfer_id, async move {
                        let source_session = match idle_source_slot {
                            Some(session) => session,
                            None => match open_transfer_session(
                                &source.handle,
                                TransferDirection::Download,
                                &cancel,
                            )
                            .await
                            {
                                Ok((session, single_channel_only)) => {
                                    if single_channel_only {
                                        source.cap_transfer_concurrency(
                                            crate::pool::MIN_CHANNELS_PER_CONNECTION,
                                        );
                                    }
                                    Arc::new(TransferSessionSlot::with_facts(
                                        session,
                                        PlanTransferFacts::default(),
                                    ))
                                }
                                Err(error) if error.code == ErrorCode::Cancelled => {
                                    std::mem::drop(idle_dest_slot);
                                    std::mem::drop(source_lease);
                                    std::mem::drop(dest_lease);
                                    if is_pause_requested(&stop_reason) {
                                        if let Err(error) = event_tx
                                            .send_async(AppEvent::TransferPaused {
                                                transfer_id,
                                                bytes_done: resume_checkpoint
                                                    .as_ref()
                                                    .map_or(0, |checkpoint| {
                                                        checkpoint.committed_offset
                                                    }),
                                                bytes_total: None,
                                            })
                                            .await
                                        {
                                            warn!(error = %error, "transfer pause event dropped");
                                        }
                                        return CompletedTransfer {
                                            transfer_id,
                                            retry_route: None,
                                            auto_requeue: None,
                                            trimmed_channel_cap: None,
                                            reusable_sessions: Vec::new(),
                                            renamed_root: None,
                                            paused_job: Some(PausedJob {
                                                target: RetryConnection::DualRemote {
                                                    source_key: source.connection_key.clone(),
                                                    source: Arc::downgrade(&source),
                                                    destination_key: destination
                                                        .connection_key
                                                        .clone(),
                                                    destination: Arc::downgrade(&destination),
                                                },
                                                job: retry_job,
                                                checkpoint: resume_checkpoint.clone(),
                                            }),
                                        };
                                    }
                                    if let Err(send_error) = event_tx
                                        .send_async(AppEvent::TransferSkipped { transfer_id })
                                        .await
                                    {
                                        warn!(
                                            error = %send_error,
                                            "cancelled dual-remote source open event dropped"
                                        );
                                    }
                                    return CompletedTransfer {
                                        transfer_id,
                                        retry_route: None,
                                        auto_requeue: None,
                                        trimmed_channel_cap: None,
                                        reusable_sessions: Vec::new(),
                                        renamed_root: None,
                                        paused_job: None,
                                    };
                                }
                                Err(error) => {
                                    std::mem::drop(idle_dest_slot);
                                    std::mem::drop(source_lease);
                                    std::mem::drop(dest_lease);
                                    return finish_failed_dual_transfer(
                                        &event_tx,
                                        &source,
                                        &destination,
                                        plan_id,
                                        retry_job,
                                        backoff_retries,
                                        source_active_at_start,
                                        dest_active_at_start,
                                        cancel.is_cancelled(),
                                        error,
                                    )
                                    .await;
                                }
                            },
                        };
                        let dest_session = match idle_dest_slot {
                            Some(session) => session,
                            None => match open_transfer_session(
                                &destination.handle,
                                TransferDirection::Upload,
                                &cancel,
                            )
                            .await
                            {
                                Ok((session, single_channel_only)) => {
                                    if single_channel_only {
                                        destination.cap_transfer_concurrency(
                                            crate::pool::MIN_CHANNELS_PER_CONNECTION,
                                        );
                                    }
                                    Arc::new(TransferSessionSlot::with_facts(session, facts))
                                }
                                Err(error) if error.code == ErrorCode::Cancelled => {
                                    std::mem::drop(source_session);
                                    std::mem::drop(source_lease);
                                    std::mem::drop(dest_lease);
                                    if is_pause_requested(&stop_reason) {
                                        if let Err(error) = event_tx
                                            .send_async(AppEvent::TransferPaused {
                                                transfer_id,
                                                bytes_done: resume_checkpoint
                                                    .as_ref()
                                                    .map_or(0, |checkpoint| {
                                                        checkpoint.committed_offset
                                                    }),
                                                bytes_total: None,
                                            })
                                            .await
                                        {
                                            warn!(error = %error, "transfer pause event dropped");
                                        }
                                        return CompletedTransfer {
                                            transfer_id,
                                            retry_route: None,
                                            auto_requeue: None,
                                            trimmed_channel_cap: None,
                                            reusable_sessions: Vec::new(),
                                            renamed_root: None,
                                            paused_job: Some(PausedJob {
                                                target: RetryConnection::DualRemote {
                                                    source_key: source.connection_key.clone(),
                                                    source: Arc::downgrade(&source),
                                                    destination_key: destination
                                                        .connection_key
                                                        .clone(),
                                                    destination: Arc::downgrade(&destination),
                                                },
                                                job: retry_job,
                                                checkpoint: resume_checkpoint.clone(),
                                            }),
                                        };
                                    }
                                    if let Err(send_error) = event_tx
                                        .send_async(AppEvent::TransferSkipped { transfer_id })
                                        .await
                                    {
                                        warn!(
                                            error = %send_error,
                                            "cancelled dual-remote destination open event dropped"
                                        );
                                    }
                                    return CompletedTransfer {
                                        transfer_id,
                                        retry_route: None,
                                        auto_requeue: None,
                                        trimmed_channel_cap: None,
                                        reusable_sessions: Vec::new(),
                                        renamed_root: None,
                                        paused_job: None,
                                    };
                                }
                                Err(error) => {
                                    std::mem::drop(source_session);
                                    std::mem::drop(source_lease);
                                    std::mem::drop(dest_lease);
                                    return finish_failed_dual_transfer(
                                        &event_tx,
                                        &source,
                                        &destination,
                                        plan_id,
                                        retry_job,
                                        backoff_retries,
                                        source_active_at_start,
                                        dest_active_at_start,
                                        cancel.is_cancelled(),
                                        error,
                                    )
                                    .await;
                                }
                            },
                        };
                        let outcome = run_remote_relay_job(
                            source_session.clone(),
                            dest_session.clone(),
                            job,
                            plan_id,
                            event_tx.clone(),
                            cancel.clone(),
                            Arc::clone(&stop_reason),
                            Arc::clone(&bandwidth),
                            conflict_context,
                            dest_host_port,
                            same_server,
                            resume_checkpoint,
                        )
                        .await;
                        match outcome {
                            TransferJobOutcome::Failed { error } => {
                                std::mem::drop(source_session);
                                std::mem::drop(dest_session);
                                std::mem::drop(source_lease);
                                std::mem::drop(dest_lease);
                                finish_failed_dual_transfer(
                                    &event_tx,
                                    &source,
                                    &destination,
                                    plan_id,
                                    retry_job,
                                    backoff_retries,
                                    source_active_at_start,
                                    dest_active_at_start,
                                    cancel.is_cancelled(),
                                    error,
                                )
                                .await
                            }
                            TransferJobOutcome::Completed { renamed_root } => {
                                source.record_transfer_success();
                                if !same_connection {
                                    destination.record_transfer_success();
                                }
                                CompletedTransfer {
                                    transfer_id,
                                    retry_route: None,
                                    auto_requeue: None,
                                    trimmed_channel_cap: None,
                                    reusable_sessions: vec![
                                        PooledTransferSession::new(
                                            source_session,
                                            source_lease.into_idle(),
                                        ),
                                        PooledTransferSession::new(
                                            dest_session,
                                            dest_lease.into_idle(),
                                        ),
                                    ],
                                    renamed_root,
                                    paused_job: None,
                                }
                            }
                            TransferJobOutcome::Paused { checkpoint, .. } => {
                                std::mem::drop(source_session);
                                std::mem::drop(dest_session);
                                std::mem::drop(source_lease);
                                std::mem::drop(dest_lease);
                                CompletedTransfer {
                                    transfer_id,
                                    retry_route: None,
                                    auto_requeue: None,
                                    trimmed_channel_cap: None,
                                    reusable_sessions: Vec::new(),
                                    renamed_root: None,
                                    paused_job: Some(PausedJob {
                                        target: RetryConnection::DualRemote {
                                            source_key: source.connection_key.clone(),
                                            source: Arc::downgrade(&source),
                                            destination_key: destination.connection_key.clone(),
                                            destination: Arc::downgrade(&destination),
                                        },
                                        job: retry_job,
                                        checkpoint,
                                    }),
                                }
                            }
                            TransferJobOutcome::Skipped { reusable_session } => {
                                let reusable_sessions = if reusable_session {
                                    vec![
                                        PooledTransferSession::new(
                                            source_session,
                                            source_lease.into_idle(),
                                        ),
                                        PooledTransferSession::new(
                                            dest_session,
                                            dest_lease.into_idle(),
                                        ),
                                    ]
                                } else {
                                    std::mem::drop(source_session);
                                    std::mem::drop(dest_session);
                                    std::mem::drop(source_lease);
                                    std::mem::drop(dest_lease);
                                    Vec::new()
                                };
                                CompletedTransfer {
                                    transfer_id,
                                    retry_route: None,
                                    auto_requeue: None,
                                    trimmed_channel_cap: None,
                                    reusable_sessions,
                                    renamed_root: None,
                                    paused_job: None,
                                }
                            }
                        }
                    });
                }
            }
        }
    }
}

fn rewrite_destination_prefix(
    destination: &TransferEndpoint,
    old_root: &TransferEndpoint,
    new_root: &TransferEndpoint,
) -> Option<TransferEndpoint> {
    match (destination, old_root, new_root) {
        (
            TransferEndpoint::Local(dest),
            TransferEndpoint::Local(old),
            TransferEndpoint::Local(new),
        ) => {
            let relative = std::path::Path::new(dest.as_str())
                .strip_prefix(std::path::Path::new(old.as_str()))
                .ok()?;
            let rewritten = if relative.as_os_str().is_empty() {
                std::path::PathBuf::from(new.as_str())
            } else {
                std::path::Path::new(new.as_str()).join(relative)
            };
            Some(TransferEndpoint::Local(macsftp_core::LocalPath::new(
                rewritten.to_string_lossy().into_owned(),
            )))
        }
        (
            TransferEndpoint::Remote(dest),
            TransferEndpoint::Remote(old),
            TransferEndpoint::Remote(new),
        ) => {
            let dest_str = dest.as_str().trim_end_matches('/');
            let old_str = old.as_str().trim_end_matches('/');
            let new_str = new.as_str().trim_end_matches('/');
            if dest_str == old_str {
                return Some(TransferEndpoint::Remote(new.clone()));
            }
            let suffix = dest_str.strip_prefix(old_str)?;
            if !suffix.starts_with('/') {
                return None;
            }
            Some(TransferEndpoint::Remote(macsftp_core::RemotePath::new(
                format!("{new_str}{suffix}"),
            )))
        }
        _ => None,
    }
}

fn is_concurrency_sensitive_error(error: &macsftp_core::UserFacingError) -> bool {
    error.retryable && matches!(error.code, ErrorCode::ChannelClosed | ErrorCode::Unknown)
}

#[allow(clippy::too_many_arguments)]
async fn finish_failed_transfer(
    event_tx: &flume::Sender<AppEvent>,
    connection: &Arc<SharedConnection>,
    plan_id: TransferPlanId,
    job: TransferJob,
    backoff_retries: u8,
    active_at_start: usize,
    cancelled: bool,
    error: macsftp_core::UserFacingError,
) -> CompletedTransfer {
    let transfer_id = job.id;
    let reduced = if !cancelled
        && active_at_start > crate::pool::MIN_CHANNELS_PER_CONNECTION
        && is_concurrency_sensitive_error(&error)
    {
        connection.reduce_transfer_concurrency(active_at_start)
    } else {
        None
    };
    if let Some(new_cap) = reduced {
        warn!(
            target: "macsftp_sftp::transfer",
            host_port = %connection.host_port_string,
            active_at_start,
            new_cap,
            "reduced per-connection transfer channel concurrency after concurrent failure"
        );
    }
    let current_cap = connection.max_transfer_channels();
    let can_auto_requeue = !cancelled
        && backoff_retries < MAX_CONCURRENCY_BACKOFF_RETRIES
        && active_at_start > crate::pool::MIN_CHANNELS_PER_CONNECTION
        && current_cap < active_at_start
        && is_concurrency_sensitive_error(&error);
    if can_auto_requeue {
        return CompletedTransfer {
            transfer_id,
            retry_route: None,
            auto_requeue: Some(QueuedTransfer {
                target: TransferTarget::Remote(Arc::clone(connection)),
                plan_id,
                job,
                backoff_retries: backoff_retries + 1,
            }),
            trimmed_channel_cap: reduced.or(Some(current_cap)),
            reusable_sessions: Vec::new(),
            renamed_root: None,
            paused_job: None,
        };
    }

    let retryable = error.retryable;
    if let Err(send_error) = event_tx
        .send_async(AppEvent::TransferFailed(TransferFailure {
            transfer_id,
            error,
        }))
        .await
    {
        warn!(error = %send_error, "transfer failure event dropped");
    }
    let retry_route = retryable.then_some(RetryRoute {
        target: RetryConnection::Remote {
            connection_key: connection.connection_key.clone(),
            connection: Arc::downgrade(connection),
        },
        plan_id,
        job,
    });
    CompletedTransfer {
        transfer_id,
        retry_route,
        auto_requeue: None,
        trimmed_channel_cap: reduced,
        reusable_sessions: Vec::new(),
        renamed_root: None,
        paused_job: None,
    }
}

fn retry_connection_from_target(target: &TransferTarget) -> RetryConnection {
    match target {
        TransferTarget::LocalOnly => RetryConnection::LocalOnly,
        TransferTarget::Remote(connection) => RetryConnection::Remote {
            connection_key: connection.connection_key.clone(),
            connection: Arc::downgrade(connection),
        },
        TransferTarget::DualRemote {
            source,
            destination,
        } => RetryConnection::DualRemote {
            source_key: source.connection_key.clone(),
            source: Arc::downgrade(source),
            destination_key: destination.connection_key.clone(),
            destination: Arc::downgrade(destination),
        },
    }
}

fn target_channel_budget(target: &TransferTarget) -> TransferChannelBudget {
    match target {
        TransferTarget::LocalOnly => TransferChannelBudget::Ready,
        TransferTarget::Remote(connection) => connection.transfer_channel_budget(1, 0),
        TransferTarget::DualRemote {
            source,
            destination,
        } => {
            if Arc::ptr_eq(source, destination) {
                source.transfer_channel_budget(2, 0)
            } else {
                match (
                    source.transfer_channel_budget(1, 0),
                    destination.transfer_channel_budget(1, 0),
                ) {
                    (TransferChannelBudget::ExceedsCeiling, _)
                    | (_, TransferChannelBudget::ExceedsCeiling) => {
                        TransferChannelBudget::ExceedsCeiling
                    }
                    (TransferChannelBudget::Ready, TransferChannelBudget::Ready) => {
                        TransferChannelBudget::Ready
                    }
                    _ => TransferChannelBudget::Wait,
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_failed_dual_transfer(
    event_tx: &flume::Sender<AppEvent>,
    source: &Arc<SharedConnection>,
    destination: &Arc<SharedConnection>,
    plan_id: TransferPlanId,
    job: TransferJob,
    backoff_retries: u8,
    source_active_at_start: usize,
    dest_active_at_start: usize,
    cancelled: bool,
    error: macsftp_core::UserFacingError,
) -> CompletedTransfer {
    let transfer_id = job.id;
    let same_connection = Arc::ptr_eq(source, destination);
    let mut reduced = None;
    if !cancelled && is_concurrency_sensitive_error(&error) {
        if source_active_at_start > crate::pool::MIN_CHANNELS_PER_CONNECTION {
            reduced = source.reduce_transfer_concurrency(source_active_at_start);
        }
        if !same_connection && dest_active_at_start > crate::pool::MIN_CHANNELS_PER_CONNECTION {
            let dest_reduced = destination.reduce_transfer_concurrency(dest_active_at_start);
            reduced = reduced.or(dest_reduced);
        }
    }
    let target = TransferTarget::DualRemote {
        source: Arc::clone(source),
        destination: Arc::clone(destination),
    };
    let source_cap = source.max_transfer_channels();
    let dest_cap = destination.max_transfer_channels();
    let cap_lowered = source_cap < source_active_at_start || dest_cap < dest_active_at_start;
    let can_auto_requeue = !cancelled
        && backoff_retries < MAX_CONCURRENCY_BACKOFF_RETRIES
        && cap_lowered
        && target_channel_budget(&target) != TransferChannelBudget::ExceedsCeiling
        && is_concurrency_sensitive_error(&error);
    if can_auto_requeue {
        return CompletedTransfer {
            transfer_id,
            retry_route: None,
            auto_requeue: Some(QueuedTransfer {
                target,
                plan_id,
                job,
                backoff_retries: backoff_retries + 1,
            }),
            trimmed_channel_cap: reduced.or(Some(source_cap.min(dest_cap))),
            reusable_sessions: Vec::new(),
            renamed_root: None,
            paused_job: None,
        };
    }

    let retryable = error.retryable;
    if let Err(send_error) = event_tx
        .send_async(AppEvent::TransferFailed(TransferFailure {
            transfer_id,
            error,
        }))
        .await
    {
        warn!(error = %send_error, "dual-remote transfer failure event dropped");
    }
    let retry_route = retryable.then_some(RetryRoute {
        target: RetryConnection::DualRemote {
            source_key: source.connection_key.clone(),
            source: Arc::downgrade(source),
            destination_key: destination.connection_key.clone(),
            destination: Arc::downgrade(destination),
        },
        plan_id,
        job,
    });
    CompletedTransfer {
        transfer_id,
        retry_route,
        auto_requeue: None,
        trimmed_channel_cap: reduced,
        reusable_sessions: Vec::new(),
        renamed_root: None,
        paused_job: None,
    }
}

async fn emit_remote_transfer_preparation_failed(
    event_tx: &flume::Sender<AppEvent>,
    plan_id: TransferPlanId,
    detail: &'static str,
) {
    if let Err(error) = event_tx
        .send_async(AppEvent::TransferPlanFailed {
            plan_id,
            error: UserFacingError::new(
                ErrorCode::ChannelClosed,
                "Remote Transfer Preparation Failed",
                detail,
            )
            .with_retryable(true),
        })
        .await
    {
        warn!(
            error = %error,
            plan_id = plan_id.0,
            "remote transfer preparation failure event dropped"
        );
    }
}

async fn emit_download_preparation_failed(
    event_tx: &flume::Sender<AppEvent>,
    plan_id: TransferPlanId,
) {
    if let Err(error) = event_tx
        .send_async(AppEvent::TransferPlanFailed {
            plan_id,
            error: UserFacingError::new(
                ErrorCode::ChannelClosed,
                "Download Preparation Failed",
                "The connected session is no longer available. Reconnect and try again.",
            )
            .with_retryable(true),
        })
        .await
    {
        warn!(
            error = %error,
            plan_id = plan_id.0,
            "download preparation failure event dropped"
        );
    }
}

pub(crate) fn transfer_handoff_error(detail: &'static str) -> UserFacingError {
    UserFacingError::new(ErrorCode::ChannelClosed, "Transfer Couldn’t Start", detail)
}

async fn emit_plan_cancelled(event_tx: &flume::Sender<AppEvent>, plan_id: TransferPlanId) {
    if let Err(error) = event_tx
        .send_async(AppEvent::TransferPlanCancelled { plan_id })
        .await
    {
        warn!(
            error = %error,
            plan_id = plan_id.0,
            "plan cancellation event dropped"
        );
    }
}

pub(crate) async fn fail_planned_jobs(
    event_tx: &flume::Sender<AppEvent>,
    jobs: Vec<TransferJob>,
    error: UserFacingError,
) {
    for job in jobs {
        if let Err(send_error) = event_tx
            .send_async(AppEvent::TransferFailed(TransferFailure {
                transfer_id: job.id,
                error: error.clone(),
            }))
            .await
        {
            warn!(error = %send_error, "transfer handoff failure event dropped");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostTrustConfig;
    use crate::known_hosts::KnownHostsStore;
    use crate::trust::TrustRegistry;
    use macsftp_core::{
        AuthCredential, ConflictPolicy, ConnectionKey, ConnectionPoolIdentity, ConnectionSettings,
        LocalPath, MetadataPolicy, RemoteEventScope, RemotePath, SessionId, TabId, Timestamp,
        TransferDirection, TransferEndpoint, TransferId, TransferJob, TransferPlanId,
        TransferState,
    };
    use macsftp_test_support::SshTestServer;

    struct NoopSessionSource;

    impl TransferSessionSource for NoopSessionSource {
        fn session_request_tx(
            &self,
            _tab_id: TabId,
            _session_epoch: u64,
        ) -> Option<flume::Sender<RemoteSessionRequest>> {
            None
        }
    }

    impl TransferManager {
        fn new_for_test(
            event_tx: flume::Sender<AppEvent>,
            next_conflict_id: Arc<AtomicU64>,
            connection_manager: Arc<ConnectionManager>,
        ) -> Self {
            Self::new(
                event_tx,
                next_conflict_id,
                connection_manager,
                Arc::new(NoopSessionSource),
            )
        }

        async fn enqueue_for_test(
            &mut self,
            connection: Arc<SharedConnection>,
            plan_id: TransferPlanId,
            jobs: Vec<TransferJob>,
            record_root: bool,
        ) {
            self.enqueue(
                TransferTarget::Remote(connection),
                plan_id,
                jobs,
                record_root,
                None,
                &HashSet::new(),
            )
            .await;
        }

        async fn handle_test_request(&mut self, request: TransferManagerRequest) {
            self.handle_request(request, false).await;
        }
    }

    async fn connect_test_server(server: &SshTestServer) -> Arc<SharedConnection> {
        let (event_tx, _event_rx) = flume::bounded(64);
        let app_known_hosts_path = server.fixture_dir.join("app_known_hosts");
        let line = format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key);
        std::fs::write(&app_known_hosts_path, line).expect("app known_hosts must be prefilled");

        let known_hosts = Arc::new(Mutex::new(KnownHostsStore::load(
            &app_known_hosts_path,
            None,
        )));
        let trust_config = Arc::new(HostTrustConfig::new(app_known_hosts_path.clone(), None));
        let trust_registry = Arc::new(TrustRegistry::new());

        let settings = ConnectionSettings {
            host: "127.0.0.1".to_string(),
            port: server.port,
            username: server.username.clone(),
            auth: AuthCredential::PrivateKey {
                key_path: server.client_key_path.display().to_string(),
                passphrase: None,
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };

        let cm = Arc::new(ConnectionManager::new());
        let scope = RemoteEventScope::new(TabId(1), SessionId(1), 1);
        let mut connect_rx = cm.get_or_connect(
            &settings,
            &ConnectionPoolIdentity::Ephemeral(SessionId(1)),
            &scope,
            known_hosts,
            trust_config,
            trust_registry,
            event_tx,
            CancellationToken::new(),
        );

        match connect_rx
            .recv()
            .await
            .expect("connect response receiver must produce a result")
        {
            Ok(shared) => shared,
            Err(e) => panic!("connect failed: {e:?}"),
        }
    }

    fn dummy_job(id: u64, direction: TransferDirection) -> TransferJob {
        TransferJob {
            id: TransferId(id),
            direction,
            source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/src-{id}"))),
            destination: TransferEndpoint::Remote(RemotePath::new(format!("/tmp/dest-{id}"))),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(0),
        }
    }

    #[tokio::test]
    async fn disconnected_resume_keeps_whole_plan_paused_without_dropping_jobs() {
        let (event_tx, event_rx) = flume::bounded(16);
        let mut manager = TransferManager::new_for_test(
            event_tx,
            Arc::new(AtomicU64::new(1)),
            Arc::new(ConnectionManager::new()),
        );
        let plan_id = TransferPlanId(7788);
        let unavailable = RetryConnection::Remote {
            connection_key: ConnectionKey {
                host: "127.0.0.1".to_string(),
                port: 2222,
                username: "offline".to_string(),
                identity: ConnectionPoolIdentity::Ephemeral(SessionId(99)),
            },
            connection: Weak::new(),
        };
        let mut local_job = dummy_job(901, TransferDirection::LocalCopy);
        local_job.destination = TransferEndpoint::Local(LocalPath::new("/tmp/dst-901"));
        manager.paused_plans.insert(
            plan_id,
            PausedPlan {
                planning_command: None,
                jobs: vec![
                    PausedJob {
                        target: RetryConnection::LocalOnly,
                        job: local_job,
                        checkpoint: Some(ResumeCheckpoint {
                            part_path: "/tmp/part-901".to_string(),
                            committed_offset: 4096,
                            source_size: 8192,
                            source_mtime: None,
                        }),
                    },
                    PausedJob {
                        target: unavailable,
                        job: dummy_job(902, TransferDirection::Upload),
                        checkpoint: None,
                    },
                ],
            },
        );

        manager.resume_plan(plan_id, false).await;

        assert!(manager.pending.is_empty(), "no partial jobs may be queued");
        assert!(manager.resume_checkpoints.is_empty());
        let paused = manager
            .paused_plans
            .get(&plan_id)
            .expect("plan must remain resumable while disconnected");
        assert_eq!(paused.jobs.len(), 2, "resolved jobs must not be dropped");
        assert!(
            paused
                .jobs
                .iter()
                .any(|entry| entry.job.id == TransferId(901))
        );
        let events: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        assert!(events.iter().any(|event| matches!(
            event,
            AppEvent::TransferWarning(warning) if warning.transfer_id == TransferId(902)
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            AppEvent::TransferFailed(_)
                | AppEvent::TransferPlanFailed { .. }
                | AppEvent::TransferPlanResumed { .. }
        )));

        manager.paused_plans.insert(
            plan_id,
            PausedPlan {
                planning_command: None,
                jobs: Vec::new(),
            },
        );
        manager.resume_plan(plan_id, false).await;
        assert!(
            manager.paused_plans.contains_key(&plan_id),
            "resuming before draining paused workers finish must keep the paused plan registered"
        );
    }

    #[tokio::test]
    async fn test_next_queued_position_fair_scheduling() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_1 = TransferPlanId(1);
        let plan_2 = TransferPlanId(2);

        // Plans are enqueued as a whole, root job first.
        manager
            .enqueue_for_test(
                connection.clone(),
                plan_1,
                (1..=4)
                    .map(|id| dummy_job(id, TransferDirection::Upload))
                    .collect(),
                true,
            )
            .await;
        manager
            .enqueue_for_test(
                connection.clone(),
                plan_2,
                vec![dummy_job(5, TransferDirection::Upload)],
                true,
            )
            .await;

        // Case A: Neither plan is running. Queue arrival order applies -> index 0 (job 1).
        assert_eq!(manager.next_queued_position(), Some(0));

        // Simulate starting plan 1's root (job 1): it leaves the queue.
        let Some(root_1) = manager.remove_pending(0) else {
            panic!("plan 1 root must be queued");
        };
        manager.running.insert(
            root_1.job.id,
            RunningTransfer {
                plan_id: plan_1,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_1, 1);

        // Case B: Plan 1 has 1 job running, Plan 2 has 0 running.
        // Phase 1 prioritizes Plan 2 because it has 0 running jobs, even though
        // its root sits after plan 1's children.
        assert_eq!(manager.next_queued_position(), Some(3));

        // The root finished; one of its children is now the running job.
        manager.running.remove(&TransferId(1));
        // Plan 2's root starts running as well.
        let Some(root_2) = manager.remove_pending(3) else {
            panic!("plan 2 root must be queued");
        };
        manager.running.insert(
            root_2.job.id,
            RunningTransfer {
                plan_id: plan_2,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_2, 1);

        // Case C: Phase 1 finds no idle plan; phase 2 picks plan 1's first
        // child, whose root already completed.
        assert_eq!(manager.next_queued_position(), Some(0));
    }

    #[tokio::test]
    async fn test_plan_root_blocks_children_until_it_completes() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(9);
        let jobs: Vec<TransferJob> = (1..=4)
            .map(|id| dummy_job(id, TransferDirection::Download))
            .collect();
        manager
            .enqueue_for_test(connection, plan_id, jobs, true)
            .await;

        // A folder plan's first job removes the destination tree; it must run
        // alone before any child starts.
        assert_eq!(manager.next_queued_position(), Some(0));
        let Some(root) = manager.remove_pending(0) else {
            panic!("root job must be queued");
        };
        manager.running.insert(
            root.job.id,
            RunningTransfer {
                plan_id,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_id, 1);
        assert_eq!(
            manager.next_queued_position(),
            None,
            "children must wait while the plan root is running"
        );

        // Root finished: its children may now fill the per-plan window.
        manager.running.remove(&root.job.id);
        manager.running_per_plan.insert(plan_id, 0);
        assert_eq!(manager.next_queued_position(), Some(0));
    }

    #[test]
    fn retried_plan_root_may_not_clear_destination_after_children_started() {
        let (event_tx, _event_rx) = flume::bounded(1);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);
        let plan_id = TransferPlanId(4);
        manager.plan_root_jobs.insert(plan_id, TransferId(1));

        assert!(
            manager.take_destination_clear_permission(plan_id, TransferId(1)),
            "the root may clear the destination before any child starts"
        );
        assert!(
            !manager.take_destination_clear_permission(plan_id, TransferId(2)),
            "children never clear the destination"
        );
        assert!(
            !manager.take_destination_clear_permission(plan_id, TransferId(1)),
            "a retried root must not delete output written by children"
        );
    }

    #[tokio::test]
    async fn test_per_plan_concurrency_limit() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_1 = TransferPlanId(1);
        let plan_2 = TransferPlanId(2);

        for i in 1..=5 {
            manager
                .enqueue_for_test(
                    connection.clone(),
                    plan_1,
                    vec![dummy_job(i, TransferDirection::Upload)],
                    true,
                )
                .await;
        }

        // Set Plan 1 to MAX_CONCURRENT_PER_PLAN (4)
        manager
            .running_per_plan
            .insert(plan_1, MAX_CONCURRENT_PER_PLAN);

        // All pending jobs belong to Plan 1, which is at the per-plan cap -> None
        assert_eq!(manager.next_queued_position(), None);

        // Enqueue a job for Plan 2
        manager
            .enqueue_for_test(
                connection.clone(),
                plan_2,
                vec![dummy_job(10, TransferDirection::Upload)],
                true,
            )
            .await;

        // Plan 2 is not at cap (0 running), so its position should be returned (index 5)
        assert_eq!(manager.next_queued_position(), Some(5));
    }

    #[tokio::test]
    async fn test_handle_completed_decrement_and_idle_cleanup() {
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_1 = TransferPlanId(1);
        manager
            .plan_policies
            .lock()
            .expect("mutex lock should succeed")
            .insert(plan_1, ConflictPolicy::OverwriteAll);

        // Simulate 2 running jobs for Plan 1
        manager.running.insert(
            TransferId(1),
            RunningTransfer {
                plan_id: plan_1,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running.insert(
            TransferId(2),
            RunningTransfer {
                plan_id: plan_1,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_1, 2);

        // Job 1 completes without retry
        manager.handle_completed(CompletedTransfer {
            transfer_id: TransferId(1),
            retry_route: None,
            auto_requeue: None,
            trimmed_channel_cap: None,
            reusable_sessions: Vec::new(),
            renamed_root: None,
            paused_job: None,
        });

        assert!(!manager.running.contains_key(&TransferId(1)));
        assert_eq!(manager.running_per_plan.get(&plan_1), Some(&1));
        // Plan 1 still has running job 2, so policy is retained
        assert!(
            manager
                .plan_policies
                .lock()
                .expect("mutex lock should succeed")
                .contains_key(&plan_1)
        );

        // Job 2 completes without retry
        manager.handle_completed(CompletedTransfer {
            transfer_id: TransferId(2),
            retry_route: None,
            auto_requeue: None,
            trimmed_channel_cap: None,
            reusable_sessions: Vec::new(),
            renamed_root: None,
            paused_job: None,
        });

        assert!(!manager.running.contains_key(&TransferId(2)));
        // Counter reached 0, so key is removed from running_per_plan
        assert!(!manager.running_per_plan.contains_key(&plan_1));
        // Plan 1 is now completely idle (no pending, no running, no retry), so policy is cleaned up!
        assert!(
            !manager
                .plan_policies
                .lock()
                .expect("mutex lock should succeed")
                .contains_key(&plan_1)
        );
    }

    #[tokio::test]
    async fn test_handle_completed_retry_route_preserves_policy() {
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_1 = TransferPlanId(1);
        manager
            .plan_policies
            .lock()
            .expect("mutex lock should succeed")
            .insert(plan_1, ConflictPolicy::OverwriteAll);

        manager.running.insert(
            TransferId(1),
            RunningTransfer {
                plan_id: plan_1,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_1, 1);

        let retry = RetryRoute {
            target: RetryConnection::Remote {
                connection_key: ConnectionKey {
                    host: "127.0.0.1".to_string(),
                    port: 22,
                    username: "user".to_string(),
                    identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                },
                connection: Weak::new(),
            },
            plan_id: plan_1,
            job: dummy_job(1, TransferDirection::Upload),
        };

        // Job completes with retry route
        manager.handle_completed(CompletedTransfer {
            transfer_id: TransferId(1),
            retry_route: Some(retry),
            auto_requeue: None,
            trimmed_channel_cap: None,
            reusable_sessions: Vec::new(),
            renamed_root: None,
            paused_job: None,
        });

        assert!(!manager.running.contains_key(&TransferId(1)));
        assert!(!manager.running_per_plan.contains_key(&plan_1));
        assert!(manager.retry_routes.contains_key(&TransferId(1)));
        // Because a retry route exists for Plan 1, the policy must NOT be removed!
        assert!(
            manager
                .plan_policies
                .lock()
                .expect("mutex lock should succeed")
                .contains_key(&plan_1)
        );
    }

    #[tokio::test]
    async fn test_cleanup_plan_if_idle_conditions() {
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(99);

        // Condition 1: Running exists -> policy retained
        manager
            .plan_policies
            .lock()
            .expect("mutex lock should succeed")
            .insert(plan_id, ConflictPolicy::OverwriteAll);
        manager.running_per_plan.insert(plan_id, 1);
        manager.cleanup_plan_if_idle(plan_id);
        assert!(
            manager
                .plan_policies
                .lock()
                .expect("mutex lock should succeed")
                .contains_key(&plan_id)
        );

        // Condition 2: Running cleared, but retry route exists -> policy retained
        manager.running_per_plan.remove(&plan_id);
        manager.retry_routes.insert(
            TransferId(999),
            RetryRoute {
                target: RetryConnection::Remote {
                    connection_key: ConnectionKey {
                        host: "localhost".to_string(),
                        port: 22,
                        username: "user".to_string(),
                        identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                    },
                    connection: Weak::new(),
                },
                plan_id,
                job: dummy_job(999, TransferDirection::Upload),
            },
        );
        manager.cleanup_plan_if_idle(plan_id);
        assert!(
            manager
                .plan_policies
                .lock()
                .expect("mutex lock should succeed")
                .contains_key(&plan_id)
        );

        // Condition 3: Retry route cleared -> policy removed
        manager.retry_routes.remove(&TransferId(999));
        manager.cleanup_plan_if_idle(plan_id);
        assert!(
            !manager
                .plan_policies
                .lock()
                .expect("mutex lock should succeed")
                .contains_key(&plan_id)
        );
    }

    #[tokio::test]
    async fn test_queued_transfer_cancellation() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_1 = TransferPlanId(1);
        manager
            .enqueue_for_test(
                connection.clone(),
                plan_1,
                vec![dummy_job(100, TransferDirection::Upload)],
                true,
            )
            .await;
        assert_eq!(manager.pending.len(), 1);

        // Cancel the queued transfer
        manager
            .handle_test_request(TransferManagerRequest::Cancel {
                transfer_id: TransferId(100),
                plan_id: Some(TransferPlanId(1)),
            })
            .await;

        assert_eq!(manager.pending.len(), 0);
        let event = event_rx
            .try_recv()
            .expect("the cancelled queued transfer must be reported");
        assert_eq!(
            event,
            AppEvent::TransferSkipped {
                transfer_id: TransferId(100)
            }
        );
        // Since plan has no pending, running or retry, policy is cleaned up
        assert!(
            !manager
                .plan_policies
                .lock()
                .expect("mutex lock should succeed")
                .contains_key(&plan_1)
        );
    }

    fn dummy_start_command() -> StartTransferCommand {
        StartTransferCommand {
            tab_id: TabId(1),
            session_epoch: 1,
            profile_id: macsftp_core::ProfileId(1),
            remote_connection_key: None,
            destination_remote: None,
            direction: TransferDirection::Upload,
            sources: vec![TransferEndpoint::Local(LocalPath::new("/tmp/source"))],
            destination: TransferEndpoint::Remote(RemotePath::new("/remote/dest")),
            conflict_policy: ConflictPolicy::Ask,
            metadata_policy: MetadataPolicy::default(),
            exclude_patterns: Vec::new(),
        }
    }

    #[tokio::test]
    async fn cancelling_the_plan_root_during_planning_cancels_the_whole_plan() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(1);
        manager.planning_plans.insert(
            plan_id,
            PlanningPlan {
                root_job_id: TransferId(100),
                cancel: CancellationToken::new(),
                paused: false,
                cancelled_children: HashSet::new(),
                retry_command: dummy_start_command(),
            },
        );
        manager
            .handle_test_request(TransferManagerRequest::Cancel {
                transfer_id: TransferId(100),
                plan_id: Some(plan_id),
            })
            .await;
        assert!(
            event_rx.try_recv().is_err(),
            "cancelling while planning is still running waits for the planning finish"
        );

        manager
            .handle_planning_finished(PlanningFinished {
                plan_id,
                outcome: PlanningOutcome::Ready {
                    target: TransferTarget::Remote(connection),
                    jobs: vec![
                        dummy_job(100, TransferDirection::Upload),
                        dummy_job(101, TransferDirection::Upload),
                        dummy_job(102, TransferDirection::Upload),
                    ],
                },
            })
            .await;

        assert!(
            manager.pending.is_empty(),
            "cancelling the root must stop the whole plan, not just the root job"
        );
        assert!(
            !manager.planning_plans.contains_key(&plan_id),
            "planning state must be removed once planning finishes"
        );
        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            vec![AppEvent::TransferPlanCancelled { plan_id }],
            "one plan event covers the root and every child"
        );
    }

    #[tokio::test]
    async fn cancelling_a_child_during_planning_skips_it_when_enqueued() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_1 = TransferPlanId(1);
        manager.planning_plans.insert(
            plan_1,
            PlanningPlan {
                root_job_id: TransferId(100),
                cancel: CancellationToken::new(),
                paused: false,
                cancelled_children: HashSet::new(),
                retry_command: dummy_start_command(),
            },
        );

        // Cancel a child (101) while its plan is still being planned.
        manager
            .handle_test_request(TransferManagerRequest::Cancel {
                transfer_id: TransferId(101),
                plan_id: Some(plan_1),
            })
            .await;

        assert!(
            event_rx.try_recv().is_err(),
            "a planning-phase child cancel must not emit an event before enqueue"
        );

        manager
            .handle_planning_finished(PlanningFinished {
                plan_id: plan_1,
                outcome: PlanningOutcome::Ready {
                    target: TransferTarget::Remote(connection),
                    jobs: vec![
                        dummy_job(100, TransferDirection::Upload),
                        dummy_job(101, TransferDirection::Upload),
                    ],
                },
            })
            .await;

        // Only the cancelled child is skipped; the root still runs.
        assert_eq!(manager.pending.len(), 1);
        assert_eq!(manager.pending[0].job.id, TransferId(100));

        let event = event_rx
            .try_recv()
            .expect("the skipped job must be reported once it reaches the queue");
        assert_eq!(
            event,
            AppEvent::TransferSkipped {
                transfer_id: TransferId(101)
            }
        );
    }

    #[tokio::test]
    async fn failed_planning_drops_child_cancellations_and_records_retry() {
        let (event_tx, event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(1);
        manager.planning_plans.insert(
            plan_id,
            PlanningPlan {
                root_job_id: TransferId(100),
                cancel: CancellationToken::new(),
                paused: false,
                cancelled_children: HashSet::from([TransferId(101)]),
                retry_command: dummy_start_command(),
            },
        );

        manager
            .handle_planning_finished(PlanningFinished {
                plan_id,
                outcome: PlanningOutcome::Failed,
            })
            .await;

        assert!(
            !manager.planning_plans.contains_key(&plan_id),
            "failed planning must drop per-plan cancellation records"
        );
        assert!(
            manager.planning_retries.contains_key(&TransferId(100)),
            "failed planning must retain the command for retry"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "planning failure bookkeeping must not emit spurious events"
        );
    }

    #[tokio::test]
    async fn cancel_plan_stops_queued_jobs_and_reports_once() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(7);
        manager
            .enqueue_for_test(
                connection,
                plan_id,
                vec![
                    dummy_job(500, TransferDirection::Upload),
                    dummy_job(501, TransferDirection::Upload),
                    dummy_job(502, TransferDirection::Upload),
                ],
                true,
            )
            .await;
        assert_eq!(manager.pending.len(), 3);

        manager.cancel_plan(plan_id).await;

        assert!(manager.pending.is_empty(), "the whole plan must stop");
        assert!(
            !manager.plan_root_jobs.contains_key(&plan_id),
            "the plan must not keep root bookkeeping after cancellation"
        );
        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            vec![AppEvent::TransferPlanCancelled { plan_id }],
            "one plan event covers every queued job"
        );
    }

    #[tokio::test]
    async fn cancel_of_an_untracked_transfer_does_not_rewrite_its_state() {
        let (event_tx, event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        manager
            .handle_test_request(TransferManagerRequest::Cancel {
                transfer_id: TransferId(100),
                plan_id: Some(TransferPlanId(1)),
            })
            .await;

        assert!(
            event_rx.try_recv().is_err(),
            "cancel of an untracked transfer must not emit TransferSkipped"
        );
        assert!(manager.pending.is_empty());
        assert!(manager.running.is_empty());
    }

    #[tokio::test]
    async fn retry_enqueues_previously_failed_route() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(1);
        manager.retry_routes.insert(
            TransferId(100),
            RetryRoute {
                target: RetryConnection::Remote {
                    connection_key: ConnectionKey {
                        host: "127.0.0.1".to_string(),
                        port: server.port,
                        username: server.username.clone(),
                        identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                    },
                    connection: Arc::downgrade(&connection),
                },
                plan_id,
                job: dummy_job(100, TransferDirection::Upload),
            },
        );

        manager
            .handle_test_request(TransferManagerRequest::Cancel {
                transfer_id: TransferId(100),
                plan_id: Some(TransferPlanId(1)),
            })
            .await;
        manager
            .handle_test_request(TransferManagerRequest::Retry {
                transfer_id: TransferId(100),
            })
            .await;

        assert_eq!(manager.pending.len(), 1, "retry must enqueue the job");
        assert_eq!(manager.pending[0].job.id, TransferId(100));
        assert!(
            event_rx.try_recv().is_err(),
            "a retried transfer must not be reported as skipped"
        );
    }

    #[tokio::test]
    async fn idle_sessions_are_reused_per_plan_and_direction() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let (upload, _) = open_transfer_session(
            &connection.handle,
            TransferDirection::Upload,
            &CancellationToken::new(),
        )
        .await
        .expect("upload session should open against the test server");
        let slot = Arc::new(TransferSessionSlot::new(upload));
        let (_, lease) = connection.reserve_transfer_channel();
        let session = PooledTransferSession::new(slot.clone(), lease.into_idle());
        let plan_id = TransferPlanId(1);

        let other_plan = TransferPlanId(2);
        assert!(
            manager
                .take_idle_session(other_plan, TransferDirection::Upload, &connection)
                .is_none(),
            "a plan must not see another plan's sessions"
        );

        manager.return_idle_session(plan_id, session);
        assert_eq!(
            connection.idle_transfer_channels(),
            1,
            "returning an idle session must keep its channel accounted for"
        );
        assert!(
            manager
                .take_idle_session(plan_id, TransferDirection::Download, &connection)
                .is_none(),
            "a download job must not take an upload session"
        );
        let taken = manager
            .take_idle_session(plan_id, TransferDirection::Upload, &connection)
            .expect("the plan's upload session should be reusable");
        assert!(Arc::ptr_eq(&taken.slot, &slot));

        // A plan that still has queued work keeps its session.
        manager.return_idle_session(plan_id, taken);
        manager.push_pending(QueuedTransfer {
            target: TransferTarget::Remote(connection.clone()),
            plan_id,
            job: dummy_job(7, TransferDirection::Upload),
            backoff_retries: 0,
        });
        manager.cleanup_plan_if_idle(plan_id);
        assert!(
            manager.idle_sessions.contains_key(&plan_id),
            "a plan with pending jobs must keep its idle sessions"
        );

        manager.clear_pending();
        manager.cleanup_plan_if_idle(plan_id);
        assert!(
            manager.idle_sessions.is_empty(),
            "an idle plan must release its pooled sessions"
        );
        assert_eq!(
            connection.idle_transfer_channels(),
            0,
            "releasing pooled sessions must decrement idle_transfer_channels via RAII"
        );
    }

    #[tokio::test]
    async fn per_connection_channel_cap_blocks_new_jobs() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(1);
        manager
            .enqueue_for_test(
                connection.clone(),
                plan_id,
                vec![dummy_job(1, TransferDirection::Upload)],
                true,
            )
            .await;

        connection
            .channels
            .max_transfer_channels
            .store(MAX_CHANNELS_PER_CONNECTION, Ordering::Release);
        connection
            .channels
            .set_counts_for_test(crate::pool::ChannelCounts {
                browsing: MAX_CHANNELS_PER_CONNECTION,
                active_transfers: 0,
                idle_transfers: 0,
            });
        let queued = manager.pending.front().expect("job should be queued");
        assert!(
            !manager.is_eligible(queued),
            "no job may start once the connection is at its channel cap"
        );

        connection
            .channels
            .set_counts_for_test(crate::pool::ChannelCounts {
                browsing: MAX_CHANNELS_PER_CONNECTION - 1,
                active_transfers: 0,
                idle_transfers: 0,
            });
        let queued = manager.pending.front().expect("job should be queued");
        assert!(
            manager.is_eligible(queued),
            "a connection below the cap may start another job"
        );
    }

    #[tokio::test]
    async fn large_queue_dispatch_is_constant_time_and_tracks_plan_state() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, _event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_download = TransferPlanId(10);
        let jobs: Vec<TransferJob> = (1..=3000)
            .map(|id| dummy_job(id, TransferDirection::Download))
            .collect();
        manager
            .enqueue_for_test(connection.clone(), plan_download, jobs, true)
            .await;

        assert_eq!(manager.pending.len(), 3000);
        assert_eq!(manager.pending_per_plan.get(&plan_download), Some(&3000));
        assert!(manager.pending_roots.contains(&TransferId(1)));

        // First position must be the root (id 1)
        assert_eq!(manager.next_queued_position(), Some(0));

        // Start the root
        let root = manager.remove_pending(0).expect("root should be present");
        assert_eq!(root.job.id, TransferId(1));
        assert!(!manager.pending_roots.contains(&TransferId(1)));
        assert_eq!(manager.pending_per_plan.get(&plan_download), Some(&2999));

        manager.running.insert(
            TransferId(1),
            RunningTransfer {
                plan_id: plan_download,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_download, 1);

        // While root is running, children must be blocked
        assert_eq!(manager.next_queued_position(), None);

        // Root finishes
        manager.running.remove(&TransferId(1));
        manager.running_per_plan.insert(plan_download, 0);

        // Children can now start
        for i in 0..MAX_CONCURRENT_PER_PLAN {
            assert_eq!(
                manager.next_queued_position(),
                Some(0),
                "child {i} should be immediately dispatched from the front"
            );
            let child = manager.remove_pending(0).expect("child should be queued");
            manager.running.insert(
                child.job.id,
                RunningTransfer {
                    plan_id: plan_download,
                    cancel: CancellationToken::new(),
                    stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
                },
            );
            *manager.running_per_plan.entry(plan_download).or_insert(0) += 1;
        }

        // Plan 1 is now at MAX_CONCURRENT_PER_PLAN cap
        assert_eq!(manager.next_queued_position(), None);

        // Enqueue Plan 2 (upload with 500 files)
        let plan_upload = TransferPlanId(20);
        let upload_jobs: Vec<TransferJob> = (4000..4500)
            .map(|id| dummy_job(id, TransferDirection::Upload))
            .collect();
        manager
            .enqueue_for_test(connection.clone(), plan_upload, upload_jobs, true)
            .await;

        // Plan 2 has 0 running jobs and is prioritized by Phase 1
        let pos_plan_2 = manager
            .next_queued_position()
            .expect("idle plan 2 should be scheduled");
        let item_plan_2 = &manager.pending[pos_plan_2];
        assert_eq!(item_plan_2.plan_id, plan_upload);
        assert_eq!(item_plan_2.job.id, TransferId(4000));
    }

    #[tokio::test]
    async fn adaptive_concurrency_reduction_caps_channels_and_trims_idle_sessions() {
        let Some(server) = SshTestServer::spawn() else {
            return;
        };
        let connection = connect_test_server(&server).await;
        assert_eq!(
            connection.max_transfer_channels(),
            crate::pool::MIN_CHANNELS_PER_CONNECTION,
            "new connections start with slow-start cap of 2 (1 browsing + 1 transfer)"
        );
        assert_eq!(
            connection
                .channels
                .transfer_channel_ceiling
                .load(Ordering::Acquire),
            MAX_CHANNELS_PER_CONNECTION
        );

        // Slow-start ramps 2 -> 4 -> 8 -> 9 on success.
        connection.record_transfer_success();
        assert_eq!(connection.max_transfer_channels(), 4);
        connection.record_transfer_success();
        assert_eq!(connection.max_transfer_channels(), 8);
        connection.record_transfer_success();
        assert_eq!(
            connection.max_transfer_channels(),
            MAX_CHANNELS_PER_CONNECTION
        );

        // Failure at or below MIN_CHANNELS_PER_CONNECTION must not reduce concurrency.
        assert_eq!(connection.reduce_transfer_concurrency(2), None);
        assert_eq!(
            connection.max_transfer_channels(),
            MAX_CHANNELS_PER_CONNECTION
        );

        // Failure under 6 active channels halves to 3 and locks the ceiling,
        // so subsequent successes do not ramp back past 3.
        assert_eq!(connection.reduce_transfer_concurrency(6), Some(3));
        connection.record_transfer_success();
        assert_eq!(connection.max_transfer_channels(), 3);
        assert_eq!(connection.reduce_transfer_concurrency(4), Some(2));
        assert_eq!(connection.reduce_transfer_concurrency(3), None);

        let (event_tx, _event_rx) = flume::bounded(32);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(99);
        manager
            .enqueue_for_test(
                connection.clone(),
                plan_id,
                vec![dummy_job(1, TransferDirection::Upload)],
                false,
            )
            .await;

        connection
            .channels
            .set_counts_for_test(crate::pool::ChannelCounts {
                browsing: 2,
                active_transfers: 0,
                idle_transfers: 0,
            });
        assert_eq!(
            manager.next_queued_position(),
            None,
            "reduced max_transfer_channels=2 must block starting a third channel"
        );
        connection
            .channels
            .set_counts_for_test(crate::pool::ChannelCounts {
                browsing: 1,
                active_transfers: 0,
                idle_transfers: 0,
            });
        assert_eq!(
            manager.next_queued_position(),
            Some(0),
            "reduced max_transfer_channels=2 must still allow 1 transfer alongside 1 browsing channel"
        );

        // Idle sessions for the plan are cleared when channel cap is reduced.
        let s1_slot = Arc::new(TransferSessionSlot::new(
            open_transfer_session(
                &connection.handle,
                TransferDirection::Upload,
                &CancellationToken::new(),
            )
            .await
            .expect("open s1")
            .0,
        ));
        let (_, s1_lease) = connection.reserve_transfer_channel();
        let s2_slot = Arc::new(TransferSessionSlot::new(
            open_transfer_session(
                &connection.handle,
                TransferDirection::Upload,
                &CancellationToken::new(),
            )
            .await
            .expect("open s2")
            .0,
        ));
        let (_, s2_lease) = connection.reserve_transfer_channel();
        manager.return_idle_session(
            plan_id,
            PooledTransferSession::new(s1_slot, s1_lease.into_idle()),
        );
        manager.return_idle_session(
            plan_id,
            PooledTransferSession::new(s2_slot, s2_lease.into_idle()),
        );
        assert_eq!(
            manager
                .idle_sessions
                .get(&plan_id)
                .map(Vec::len)
                .unwrap_or(0),
            2
        );
        assert_eq!(connection.idle_transfer_channels(), 2);

        manager.running.insert(
            TransferId(999),
            RunningTransfer {
                plan_id,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_id, 1);
        manager.handle_completed(CompletedTransfer {
            transfer_id: TransferId(999),
            retry_route: None,
            auto_requeue: None,
            trimmed_channel_cap: Some(1),
            reusable_sessions: Vec::new(),
            renamed_root: None,
            paused_job: None,
        });
        assert_eq!(
            manager
                .idle_sessions
                .get(&plan_id)
                .map(Vec::len)
                .unwrap_or(0),
            0,
            "idle sessions must be cleared when channel cap is reduced"
        );
        assert_eq!(
            connection.idle_transfer_channels(),
            0,
            "trimmed idle sessions must release their channel leases"
        );
    }

    fn unique_local_copy_dir(label: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "macsftp-local-copy-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create local copy test dir");
        dir
    }

    fn spawn_offline_transfer_manager() -> (
        flume::Sender<TransferManagerRequest>,
        flume::Receiver<AppEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let (event_tx, event_rx) = flume::bounded(256);
        let (req_tx, req_rx) = flume::bounded(64);
        let manager = TransferManager::new_for_test(
            event_tx,
            Arc::new(AtomicU64::new(1)),
            Arc::new(ConnectionManager::new()),
        );
        let handle = tokio::spawn(manager.run(req_rx));
        (req_tx, event_rx, handle)
    }

    fn local_copy_command(
        sources: Vec<std::path::PathBuf>,
        destination: std::path::PathBuf,
        conflict_policy: ConflictPolicy,
    ) -> StartTransferCommand {
        StartTransferCommand {
            tab_id: TabId(1),
            session_epoch: 0,
            profile_id: macsftp_core::ProfileId::default(),
            remote_connection_key: None,
            destination_remote: None,
            direction: TransferDirection::LocalCopy,
            sources: sources
                .into_iter()
                .map(|p| TransferEndpoint::Local(LocalPath::new(p.display().to_string())))
                .collect(),
            destination: TransferEndpoint::Local(LocalPath::new(destination.display().to_string())),
            metadata_policy: MetadataPolicy::default(),
            conflict_policy,
            exclude_patterns: Vec::new(),
        }
    }

    async fn collect_until_terminal(
        event_rx: &flume::Receiver<AppEvent>,
        expected_children: usize,
    ) -> Vec<AppEvent> {
        let mut events = Vec::new();
        let mut terminal_children = 0usize;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv_async())
                .await
            {
                Ok(Ok(event)) => {
                    let is_plan_abort = matches!(
                        event,
                        AppEvent::TransferPlanFailed { .. }
                            | AppEvent::TransferPlanCancelled { .. }
                    );
                    if matches!(
                        event,
                        AppEvent::TransferCompleted { .. }
                            | AppEvent::TransferSkipped { .. }
                            | AppEvent::TransferFailed(_)
                    ) {
                        terminal_children += 1;
                    }
                    events.push(event);
                    if is_plan_abort
                        || (expected_children > 0 && terminal_children >= expected_children)
                    {
                        break;
                    }
                }
                _ => break,
            }
        }
        events
    }

    #[tokio::test]
    async fn local_copy_single_file_offline_succeeds_and_preserves_metadata() {
        let root = unique_local_copy_dir("single-file");
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        std::fs::create_dir_all(&src_dir).expect("create src");
        std::fs::create_dir_all(&dst_dir).expect("create dst");
        let src_file = src_dir.join("hello.bin");
        let dst_file = dst_dir.join("hello.bin");
        let payload = vec![0x5Au8; 600 * 1024]; // > 256 KiB chunk size
        std::fs::write(&src_file, &payload).expect("write src");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src_file, std::fs::Permissions::from_mode(0o751))
                .expect("set permissions");
        }
        let target_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::open(&src_file)
            .expect("open src")
            .set_times(std::fs::FileTimes::new().set_modified(target_mtime))
            .expect("set mtime");

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src_file.clone()],
                dst_file.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("send start");

        let events = collect_until_terminal(&event_rx, 1).await;
        drop(req_tx);
        let _ = handle.await;

        assert!(
            events
                .iter()
                .any(|e| matches!(e, AppEvent::TransferCompleted { .. })),
            "expected TransferCompleted, got {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                AppEvent::ResidualTempCreated(rec)
                    if rec.connection_key == "local" && rec.direction == TransferDirection::LocalCopy
            )),
            "must record local residual temp during copy"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AppEvent::ResidualTempCleared { .. })),
            "must clear residual temp after commit"
        );
        assert_eq!(std::fs::read(&dst_file).expect("read dst"), payload);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dst_file)
                .expect("dst meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o751, "file permissions must be preserved");
        }
        let dst_mtime = std::fs::metadata(&dst_file)
            .expect("dst meta")
            .modified()
            .expect("dst mtime");
        assert_eq!(
            dst_mtime
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .as_secs(),
            1_700_000_000
        );

        let leftovers: Vec<_> = std::fs::read_dir(&dst_dir)
            .expect("read dst")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".macsftp-part-"))
            .collect();
        assert!(leftovers.is_empty(), "no .macsftp-part files should remain");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_copy_part_file_is_as_private_as_its_source() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_local_copy_dir("private-part");
        let source = root.join("private.bin");
        let destination = root.join("copy.bin");
        // Sparse and large, so the copy is still running when the part file is
        // checked.
        std::fs::File::create(&source)
            .and_then(|file| file.set_len(256 * 1024 * 1024))
            .expect("create sparse source");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600))
            .expect("make source private");

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![source],
                destination.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("send start");

        let part_mode = loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(10), event_rx.recv_async())
                    .await
                    .expect("local copy must report its part file")
                    .expect("event channel must stay open");
            if let AppEvent::ResidualTempCreated(record) = event {
                // `ResidualTempCreated` is emitted eagerly before the copy
                // creates the temp file, and on APFS CoW cloning can also
                // commit the file before this task wakes up.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                let meta = loop {
                    if let Ok(meta) = std::fs::metadata(&record.path) {
                        break meta;
                    }
                    if let Ok(meta) = std::fs::metadata(&destination) {
                        break meta;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "part file or committed destination must appear"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                };
                break meta.permissions().mode() & 0o777;
            }
        };
        let events = collect_until_terminal(&event_rx, 1).await;
        drop(req_tx);
        handle.await.expect("transfer manager must stop cleanly");

        assert_eq!(part_mode, 0o600);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AppEvent::TransferCompleted { .. })),
            "expected TransferCompleted, got {events:?}"
        );
        assert_eq!(
            std::fs::metadata(&destination)
                .expect("read destination metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&root).expect("remove local copy test dir");
    }

    #[tokio::test]
    async fn local_copy_nested_directory_and_symlink_not_dereferenced() {
        let root = unique_local_copy_dir("nested-dir");
        let src_tree = root.join("tree");
        let nested = src_tree.join("sub").join("deep");
        let dst_parent = root.join("out");
        std::fs::create_dir_all(&nested).expect("create nested");
        std::fs::create_dir_all(&dst_parent).expect("create out");
        std::fs::write(src_tree.join("top.txt"), b"top").expect("top");
        std::fs::write(nested.join("leaf.txt"), b"leaf").expect("leaf");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("top.txt", src_tree.join("link-to-top")).expect("symlink");
            std::os::unix::fs::symlink("does-not-exist", src_tree.join("dangling"))
                .expect("dangling symlink");
        }

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src_tree.clone()],
                dst_parent.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("send start");

        // tree, sub, deep, top.txt, leaf.txt (+ 2 symlinks on unix)
        let expected_jobs = if cfg!(unix) { 7 } else { 5 };
        let events = collect_until_terminal(&event_rx, expected_jobs).await;
        drop(req_tx);
        let _ = handle.await;

        let completed = events
            .iter()
            .filter(|e| matches!(e, AppEvent::TransferCompleted { .. }))
            .count();
        assert_eq!(
            completed, expected_jobs,
            "all jobs must complete: {events:?}"
        );

        let copied_tree = dst_parent.join("tree");
        assert_eq!(
            std::fs::read_to_string(copied_tree.join("top.txt")).expect("top"),
            "top"
        );
        assert_eq!(
            std::fs::read_to_string(copied_tree.join("sub/deep/leaf.txt")).expect("leaf"),
            "leaf"
        );
        #[cfg(unix)]
        {
            let link_meta =
                std::fs::symlink_metadata(copied_tree.join("link-to-top")).expect("link meta");
            assert!(link_meta.file_type().is_symlink(), "must stay symlink");
            assert_eq!(
                std::fs::read_link(copied_tree.join("link-to-top")).expect("read_link"),
                std::path::PathBuf::from("top.txt")
            );
            let dangling_meta =
                std::fs::symlink_metadata(copied_tree.join("dangling")).expect("dangling meta");
            assert!(dangling_meta.file_type().is_symlink());
            assert_eq!(
                std::fs::read_link(copied_tree.join("dangling")).expect("read dangling"),
                std::path::PathBuf::from("does-not-exist")
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn local_copy_conflicts_overwrite_skip_rename_keep_both_and_apply_to_all() {
        let root = unique_local_copy_dir("conflicts");
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        std::fs::create_dir_all(&src_dir).expect("src");
        std::fs::create_dir_all(&dst_dir).expect("dst");

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();

        // 1. Overwrite via Ask prompt
        let src_a = src_dir.join("a.txt");
        let dst_a = dst_dir.join("a.txt");
        std::fs::write(&src_a, b"new-a").expect("src a");
        std::fs::write(&dst_a, b"old-a").expect("dst a");
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src_a.clone()],
                dst_a.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("start overwrite");
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(3), event_rx.recv_async())
                .await
                .expect("timeout")
                .expect("event")
            {
                AppEvent::TransferConflict(prompt) => {
                    req_tx
                        .send_async(TransferManagerRequest::ResolveConflict {
                            request_id: prompt.request_id,
                            decision: ConflictDecision::Overwrite {
                                apply_to_all: false,
                            },
                        })
                        .await
                        .expect("resolve overwrite");
                }
                AppEvent::TransferCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(std::fs::read_to_string(&dst_a).expect("dst a"), "new-a");

        // 2. Skip via Ask prompt
        std::fs::write(&dst_a, b"keep-old").expect("reset dst a");
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src_a.clone()],
                dst_a.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("start skip");
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(3), event_rx.recv_async())
                .await
                .expect("timeout")
                .expect("event")
            {
                AppEvent::TransferConflict(prompt) => {
                    req_tx
                        .send_async(TransferManagerRequest::ResolveConflict {
                            request_id: prompt.request_id,
                            decision: ConflictDecision::Skip {
                                apply_to_all: false,
                            },
                        })
                        .await
                        .expect("resolve skip");
                }
                AppEvent::TransferSkipped { .. } => break,
                _ => {}
            }
        }
        assert_eq!(std::fs::read_to_string(&dst_a).expect("dst a"), "keep-old");

        // 3. Explicit Rename via Ask prompt
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src_a.clone()],
                dst_a.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("start rename");
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(3), event_rx.recv_async())
                .await
                .expect("timeout")
                .expect("event")
            {
                AppEvent::TransferConflict(prompt) => {
                    req_tx
                        .send_async(TransferManagerRequest::ResolveConflict {
                            request_id: prompt.request_id,
                            decision: ConflictDecision::Rename {
                                new_name: "renamed.txt".into(),
                                apply_to_all: false,
                            },
                        })
                        .await
                        .expect("resolve rename");
                }
                AppEvent::TransferCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(
            std::fs::read_to_string(dst_dir.join("renamed.txt")).expect("renamed"),
            "new-a"
        );
        assert_eq!(std::fs::read_to_string(&dst_a).expect("dst a"), "keep-old");

        // 4. Keep Both (AppendCopySuffix)
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src_a.clone()],
                dst_a.clone(),
                ConflictPolicy::RenameAll(macsftp_core::RenameStrategy::AppendCopySuffix),
            ))))
            .await
            .expect("start keep-both");
        let events = collect_until_terminal(&event_rx, 1).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AppEvent::TransferCompleted { .. }))
        );
        assert_eq!(
            std::fs::read_to_string(dst_dir.join("a (copy).txt")).expect("copy"),
            "new-a"
        );

        // 5. apply_to_all skips every remaining conflict in the same plan
        let src_b = src_dir.join("b.txt");
        let src_c = src_dir.join("c.txt");
        let dst_b = dst_dir.join("b.txt");
        let dst_c = dst_dir.join("c.txt");
        std::fs::write(&src_b, b"new-b").expect("src b");
        std::fs::write(&src_c, b"new-c").expect("src c");
        std::fs::write(&dst_b, b"old-b").expect("dst b");
        std::fs::write(&dst_c, b"old-c").expect("dst c");
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src_b, src_c],
                dst_dir.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("start multi conflict");

        let mut skipped = 0usize;
        let mut resolved_once = false;
        while skipped < 2 {
            match tokio::time::timeout(std::time::Duration::from_secs(3), event_rx.recv_async())
                .await
                .expect("timeout")
                .expect("event")
            {
                AppEvent::TransferConflict(prompt) => {
                    if !resolved_once {
                        resolved_once = true;
                        req_tx
                            .send_async(TransferManagerRequest::ResolveConflict {
                                request_id: prompt.request_id,
                                decision: ConflictDecision::Skip { apply_to_all: true },
                            })
                            .await
                            .expect("resolve skip all");
                    }
                }
                AppEvent::TransferSkipped { .. } => skipped += 1,
                _ => {}
            }
        }
        assert_eq!(std::fs::read_to_string(&dst_b).expect("dst b"), "old-b");
        assert_eq!(std::fs::read_to_string(&dst_c).expect("dst c"), "old-c");

        drop(req_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn local_copy_explicit_cancel_cleans_up_part_file() {
        let root = unique_local_copy_dir("cancel");
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        std::fs::create_dir_all(&src_dir).expect("src");
        std::fs::create_dir_all(&dst_dir).expect("dst");
        let src_file = src_dir.join("large.bin");
        let dst_file = dst_dir.join("large.bin");
        std::fs::write(&src_file, vec![0xABu8; 4 * 1024 * 1024]).expect("write large");
        // Seed existing destination so conflict prompt pauses the job cleanly for cancellation,
        // and also directly test cancelling a running copy_file_chunks via CancellationToken.
        std::fs::write(&dst_file, b"existing").expect("existing");

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src_file.clone()],
                dst_file.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("start");

        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(3), event_rx.recv_async())
                .await
                .expect("timeout")
                .expect("event")
            {
                AppEvent::TransferConflict(prompt) => {
                    req_tx
                        .send_async(TransferManagerRequest::Cancel {
                            transfer_id: prompt.transfer_id,
                            plan_id: Some(prompt.plan_id),
                        })
                        .await
                        .expect("cancel");
                }
                AppEvent::TransferSkipped { .. } => break,
                _ => {}
            }
        }
        drop(req_tx);
        let _ = handle.await;

        // Also test explicit pre-cancelled token inside run_local_copy_job after temp creation:
        let (ev_tx, ev_rx) = flume::bounded(64);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let job = TransferJob {
            id: TransferId(55),
            direction: TransferDirection::LocalCopy,
            source: TransferEndpoint::Local(LocalPath::new(src_file.display().to_string())),
            destination: TransferEndpoint::Local(LocalPath::new(
                dst_dir.join("cancelled.bin").display().to_string(),
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };
        let conflict_ctx = TransferConflictContext {
            waiters: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            plan_policies: Arc::new(Mutex::new(HashMap::new())),
        };
        let outcome = run_local_copy_job(
            job,
            TransferPlanId(9),
            ev_tx,
            cancel,
            Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            conflict_ctx,
            PlanTransferFacts::default(),
            false,
            None,
        )
        .await;
        assert!(matches!(outcome, TransferJobOutcome::Skipped { .. }));
        let mut saw_skipped = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(
                ev,
                AppEvent::TransferSkipped {
                    transfer_id: TransferId(55)
                }
            ) {
                saw_skipped = true;
            }
        }
        assert!(saw_skipped);
        let leftovers: Vec<_> = std::fs::read_dir(&dst_dir)
            .expect("read dst")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".macsftp-part-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "cancelled copy must leave no .macsftp-part files"
        );
        assert!(!dst_dir.join("cancelled.bin").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn local_copy_rejects_copying_directory_into_itself_or_descendant() {
        let root = unique_local_copy_dir("self-dir");
        let dir = root.join("folder");
        let sub = dir.join("nested");
        std::fs::create_dir_all(&sub).expect("create sub");
        std::fs::write(dir.join("a.txt"), b"hello").expect("write a");

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();
        for bad_dest in [dir.clone(), sub.clone(), root.clone()] {
            req_tx
                .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                    vec![dir.clone()],
                    bad_dest,
                    ConflictPolicy::OverwriteAll,
                ))))
                .await
                .expect("start bad dir copy");
            let events = collect_until_terminal(&event_rx, 1).await;
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    AppEvent::TransferPlanFailed { error, .. }
                        if error.title.contains("Cannot Copy Folder Into Itself")
                )),
                "copying folder into itself/descendant must fail planning cleanly: {events:?}"
            );
        }
        drop(req_tx);
        let _ = handle.await;
        assert!(!dir.join("folder").exists());
        assert!(!sub.join("folder").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn local_copy_same_file_refuses_overwrite_without_truncation_but_allows_keep_both() {
        let root = unique_local_copy_dir("same-file");
        let file = root.join("precious.txt");
        std::fs::write(&file, b"do-not-truncate").expect("write precious");

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();

        // Overwrite onto self must fail safely and preserve exact original bytes.
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![file.clone()],
                file.clone(),
                ConflictPolicy::OverwriteAll,
            ))))
            .await
            .expect("start same-file overwrite");
        let events = collect_until_terminal(&event_rx, 1).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                AppEvent::TransferFailed(failure)
                    if failure.error.title.contains("Same File") && !failure.error.retryable
            )),
            "same-file overwrite must fail cleanly without retry loop: {events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("read precious"),
            "do-not-truncate",
            "source file must never be truncated or deleted"
        );

        // Keep Both onto same path creates `precious (copy).txt` safely.
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![file.clone()],
                file.clone(),
                ConflictPolicy::RenameAll(macsftp_core::RenameStrategy::AppendCopySuffix),
            ))))
            .await
            .expect("start same-file keep both");
        let events = collect_until_terminal(&event_rx, 1).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AppEvent::TransferCompleted { .. })),
            "Keep Both on same path must succeed: {events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("precious (copy).txt")).expect("read copy"),
            "do-not-truncate"
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("read original"),
            "do-not-truncate"
        );

        drop(req_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn local_copy_failure_retries_offline_without_ssh_connection() {
        let root = unique_local_copy_dir("offline-retry");
        let src = root.join("retry.txt");
        let dst_dir = root.join("dst");
        let dst = dst_dir.join("retry.txt");
        std::fs::create_dir_all(&dst_dir).expect("dst");
        std::fs::write(&src, b"retry-payload").expect("src");

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();
        // Make destination directory read-only so the first attempt fails with retryable PermissionDenied.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o555))
                .expect("chmod 555");
        }
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![src.clone()],
                dst.clone(),
                ConflictPolicy::OverwriteAll,
            ))))
            .await
            .expect("start failing copy");

        let events = collect_until_terminal(&event_rx, 1).await;
        let failed_id = events
            .iter()
            .find_map(|e| match e {
                AppEvent::TransferFailed(failure) => {
                    assert!(failure.error.retryable, "I/O failure must be retryable");
                    Some(failure.transfer_id)
                }
                _ => None,
            })
            .expect("expected initial TransferFailed");

        // Restore write permissions and retry without any SSH connection.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }
        req_tx
            .send_async(TransferManagerRequest::Retry {
                transfer_id: failed_id,
            })
            .await
            .expect("send retry");
        let retry_events = collect_until_terminal(&event_rx, 1).await;
        assert!(
            retry_events.iter().any(|e| matches!(
                e,
                AppEvent::TransferCompleted { transfer_id } if *transfer_id == failed_id
            )),
            "offline local copy retry must succeed without SSH: {retry_events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&dst).expect("read retried dst"),
            "retry-payload"
        );

        drop(req_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_copy_skips_special_file_with_unsupported_file_type_warning() {
        let root = unique_local_copy_dir("special-fifo");
        let fifo_path = root.join("pipe.fifo");
        let dst_path = root.join("pipe-copy.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo must succeed");

        let (req_tx, event_rx, handle) = spawn_offline_transfer_manager();
        req_tx
            .send_async(TransferManagerRequest::Start(Box::new(local_copy_command(
                vec![fifo_path.clone()],
                dst_path.clone(),
                ConflictPolicy::Ask,
            ))))
            .await
            .expect("start fifo copy");

        let events = collect_until_terminal(&event_rx, 1).await;
        drop(req_tx);
        let _ = handle.await;

        assert!(
            events.iter().any(|e| matches!(
                e,
                AppEvent::TransferWarning(w) if w.code == ErrorCode::UnsupportedFileType
            )),
            "FIFO must emit UnsupportedFileType warning: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AppEvent::TransferSkipped { .. })),
            "FIFO must transition cleanly to Skipped: {events:?}"
        );
        assert!(!dst_path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn same_server_dual_remote_fails_fast_when_ceiling_too_tight_and_retries_when_freed() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let src_file = server.fixture_dir.join("dual-ceiling-src.txt");
        let dst_file = server.fixture_dir.join("dual-ceiling-dst.txt");
        std::fs::write(&src_file, b"dual-ceiling-payload").expect("write src");

        let connection = connect_test_server(&server).await;
        // Simulate 1 active browsing channel and a tight bastion ceiling of 2:
        // same-server DualRemote needs 2 transfer channels (1 + 2 > 2 -> ExceedsCeiling).
        connection
            .channels
            .set_counts_for_test(crate::pool::ChannelCounts {
                browsing: 1,
                active_transfers: 0,
                idle_transfers: 0,
            });
        connection.cap_transfer_concurrency(2);

        let (event_tx, event_rx) = flume::bounded(64);
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, Arc::new(AtomicU64::new(1)), cm);

        let job = TransferJob {
            id: TransferId(501),
            direction: TransferDirection::RemoteTransfer,
            source: TransferEndpoint::Remote(RemotePath::new(src_file.display().to_string())),
            destination: TransferEndpoint::Remote(RemotePath::new(dst_file.display().to_string())),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };
        manager
            .enqueue(
                TransferTarget::DualRemote {
                    source: connection.clone(),
                    destination: connection.clone(),
                },
                TransferPlanId(50),
                vec![job],
                true,
                None,
                &HashSet::new(),
            )
            .await;

        manager.start_queued().await;
        assert!(
            manager.pending.is_empty(),
            "unsatisfiable DualRemote job must be drained immediately instead of wedging"
        );
        assert!(manager.running.is_empty());

        let failure = match event_rx.try_recv() {
            Ok(AppEvent::TransferFailed(failure)) => failure,
            other => panic!("expected immediate TransferFailed on tight ceiling, got {other:?}"),
        };
        assert_eq!(failure.transfer_id, TransferId(501));
        assert_eq!(failure.error.title, "Server Channel Limit Reached");
        assert!(failure.error.retryable);

        // Now raise ceiling (or close browsing channel) and verify DualRemote Retry succeeds!
        connection
            .channels
            .transfer_channel_ceiling
            .store(MAX_CHANNELS_PER_CONNECTION, Ordering::Release);
        manager
            .handle_request(
                TransferManagerRequest::Retry {
                    transfer_id: TransferId(501),
                },
                false,
            )
            .await;
        manager.start_queued().await;
        let join_result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            manager.running_tasks.join_next(),
        )
        .await
        .expect("retried dual-remote job should finish")
        .expect("join set should yield completed task");
        manager.handle_task_join_result(join_result).await;

        let mut completed_seen = false;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(
                event,
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(501)
                }
            ) {
                completed_seen = true;
            }
        }
        assert!(completed_seen, "retried DualRemote job must complete");
        assert_eq!(
            std::fs::read_to_string(&dst_file).expect("read dst"),
            "dual-ceiling-payload"
        );
        assert_eq!(
            connection.active_transfer_channels(),
            0,
            "all reserved transfer channels must be released"
        );
        assert_eq!(
            connection.idle_transfer_channels(),
            0,
            "completed plan must release its idle sessions and channel leases"
        );
        assert_eq!(
            connection.active_channels(),
            1,
            "only the simulated browsing channel should remain open"
        );
    }

    #[tokio::test]
    async fn idle_sessions_respect_cross_plan_cap_allow_same_plan_reuse_and_evict_when_blocking() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        // Tight ceiling = 2, 1 browsing channel -> only 1 transfer channel fits.
        connection
            .channels
            .set_counts_for_test(crate::pool::ChannelCounts {
                browsing: 1,
                active_transfers: 0,
                idle_transfers: 0,
            });
        connection.cap_transfer_concurrency(2);

        let (event_tx, event_rx) = flume::bounded(32);
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, Arc::new(AtomicU64::new(1)), cm);

        let plan_a = TransferPlanId(101);
        let plan_b = TransferPlanId(102);

        // Plan A caches 1 idle upload session (browsing=1 + idle=1 == ceiling=2).
        let (upload, _) = open_transfer_session(
            &connection.handle,
            TransferDirection::Upload,
            &CancellationToken::new(),
        )
        .await
        .expect("open upload session");
        let (_, lease) = connection.reserve_transfer_channel();
        manager.return_idle_session(
            plan_a,
            PooledTransferSession::new(
                Arc::new(TransferSessionSlot::new(upload)),
                lease.into_idle(),
            ),
        );
        assert_eq!(connection.active_channels(), 2);
        assert_eq!(connection.idle_transfer_channels(), 1);

        // Enqueue 1 upload for Plan A and 1 upload for Plan B.
        manager.push_pending(QueuedTransfer {
            target: TransferTarget::Remote(connection.clone()),
            plan_id: plan_a,
            job: dummy_job(1001, TransferDirection::Upload),
            backoff_retries: 0,
        });
        manager.push_pending(QueuedTransfer {
            target: TransferTarget::Remote(connection.clone()),
            plan_id: plan_b,
            job: dummy_job(1002, TransferDirection::Upload),
            backoff_retries: 0,
        });

        // Plan A reuses its own idle session -> Ready; Plan B must Wait (never ExceedsCeiling!).
        assert_eq!(
            manager.queued_channel_budget(&manager.pending[0]),
            TransferChannelBudget::Ready,
            "same plan reusing its own idle session must be Ready even at ceiling"
        );
        assert_eq!(
            manager.queued_channel_budget(&manager.pending[1]),
            TransferChannelBudget::Wait,
            "cross-plan job must Wait while another plan holds the only transfer slot idle"
        );
        manager.fail_unsatisfiable_pending().await;
        assert_eq!(
            manager.pending.len(),
            2,
            "fail_unsatisfiable_pending must not fail a job waiting on an idle session"
        );
        assert!(event_rx.try_recv().is_err());

        // Remove Plan A's pending job so only Plan B is waiting while Plan A still holds its idle
        // session: evict_blocking_idle_session must drop Plan A's idle session and unblock Plan B.
        let _ = manager.remove_pending(0);
        assert_eq!(manager.next_queued_position(), None);
        assert!(
            manager.evict_blocking_idle_session(),
            "blocking idle session from another plan must be evicted"
        );
        assert_eq!(connection.idle_transfer_channels(), 0);
        assert_eq!(connection.active_channels(), 1);
        assert_eq!(
            manager.next_queued_position(),
            Some(0),
            "Plan B must immediately become Ready after blocking idle session is evicted"
        );

        // A plan with only a retry_route (no pending/running) must release its idle sessions.
        let (upload2, _) = open_transfer_session(
            &connection.handle,
            TransferDirection::Upload,
            &CancellationToken::new(),
        )
        .await
        .expect("open second upload session");
        let (_, lease2) = connection.reserve_transfer_channel();
        manager.return_idle_session(
            plan_a,
            PooledTransferSession::new(
                Arc::new(TransferSessionSlot::new(upload2)),
                lease2.into_idle(),
            ),
        );
        manager.retry_routes.insert(
            TransferId(1003),
            RetryRoute {
                target: RetryConnection::Remote {
                    connection_key: connection.connection_key.clone(),
                    connection: Arc::downgrade(&connection),
                },
                plan_id: plan_a,
                job: dummy_job(1003, TransferDirection::Upload),
            },
        );
        assert_eq!(connection.idle_transfer_channels(), 1);
        manager.cleanup_plan_if_idle(plan_a);
        assert_eq!(
            connection.idle_transfer_channels(),
            0,
            "retry-only plan must not hold open idle SSH channels"
        );
    }

    #[tokio::test]
    async fn panicking_transfer_jobs_reclaim_slots_emit_failure_and_allow_subsequent_jobs_to_run() {
        let root = unique_local_copy_dir("panic-slot-reclaim");
        let src_file = root.join("after-panic-src.txt");
        let dst_file = root.join("after-panic-dst.txt");
        std::fs::write(&src_file, b"recovered-after-panics").expect("write src");

        let (event_tx, event_rx) = flume::bounded(128);
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, Arc::new(AtomicU64::new(1)), cm);

        let plan_id = TransferPlanId(777);
        manager
            .plan_policies
            .lock()
            .expect("lock plan_policies")
            .insert(plan_id, ConflictPolicy::OverwriteAll);

        // Trigger more panics than both MAX_CONCURRENT_PER_PLAN (8) and
        // MAX_CONCURRENT_TRANSFERS (12). Without JoinSet supervision this would
        // permanently wedge the scheduler.
        let total_panics = MAX_CONCURRENT_TRANSFERS + 2;
        for index in 1..=total_panics {
            let transfer_id = TransferId(9000 + index as u64);
            manager.running.insert(
                transfer_id,
                RunningTransfer {
                    plan_id,
                    cancel: CancellationToken::new(),
                    stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
                },
            );
            *manager.running_per_plan.entry(plan_id).or_insert(0) += 1;
            manager.spawn_transfer_task(transfer_id, async move {
                panic!("simulated transfer worker panic #{index}");
            });
            let join_result = manager
                .running_tasks
                .join_next()
                .await
                .expect("join set should yield panicked task");
            manager.handle_task_join_result(join_result).await;
        }

        assert!(
            manager.running.is_empty(),
            "all running slots must be reclaimed after panics"
        );
        assert!(
            manager.running_per_plan.is_empty(),
            "all per-plan running counters must return to zero"
        );
        assert!(
            manager.running_task_ids.is_empty(),
            "task id map must be empty after draining panics"
        );
        assert!(
            !manager
                .plan_policies
                .lock()
                .expect("lock plan_policies")
                .contains_key(&plan_id),
            "idle plan policy must be cleaned up after final panicked task exits"
        );

        let mut failed_ids = HashSet::new();
        while let Ok(event) = event_rx.try_recv() {
            if let AppEvent::TransferFailed(failure) = event {
                assert_eq!(failure.error.title, "Transfer Interrupted Unexpectedly");
                assert!(!failure.error.retryable);
                failed_ids.insert(failure.transfer_id);
            }
        }
        assert_eq!(
            failed_ids.len(),
            total_panics,
            "every panicked job must emit TransferFailed"
        );

        // Verify subsequent normal offline LocalCopy job schedules and completes cleanly.
        let followup_job = TransferJob {
            id: TransferId(9999),
            direction: TransferDirection::LocalCopy,
            source: TransferEndpoint::Local(LocalPath::new(src_file.display().to_string())),
            destination: TransferEndpoint::Local(LocalPath::new(dst_file.display().to_string())),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };
        manager.push_pending(QueuedTransfer {
            target: TransferTarget::LocalOnly,
            plan_id: TransferPlanId(778),
            job: followup_job,
            backoff_retries: 0,
        });
        manager.start_queued().await;
        let join_result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            manager.running_tasks.join_next(),
        )
        .await
        .expect("follow-up transfer should finish")
        .expect("join set should yield follow-up task");
        manager.handle_task_join_result(join_result).await;

        assert!(manager.running.is_empty());
        assert_eq!(
            std::fs::read_to_string(&dst_file).expect("read dst"),
            "recovered-after-panics"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn panicking_root_job_does_not_deadlock_plan_children_or_leak_plan_state() {
        let root = unique_local_copy_dir("panic-root-unblock");
        let child_src = root.join("child-src.txt");
        let child_dst = root.join("child-dst.txt");
        std::fs::write(&child_src, b"child-payload").expect("write child src");

        let (event_tx, event_rx) = flume::bounded(64);
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, Arc::new(AtomicU64::new(1)), cm);

        let plan_id = TransferPlanId(888);
        let root_id = TransferId(8801);
        let child_id = TransferId(8802);

        manager.plan_root_jobs.insert(plan_id, root_id);
        let child_job = TransferJob {
            id: child_id,
            direction: TransferDirection::LocalCopy,
            source: TransferEndpoint::Local(LocalPath::new(child_src.display().to_string())),
            destination: TransferEndpoint::Local(LocalPath::new(child_dst.display().to_string())),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };
        manager.push_pending(QueuedTransfer {
            target: TransferTarget::LocalOnly,
            plan_id,
            job: child_job,
            backoff_retries: 0,
        });

        // Simulate the root job running and panicking.
        manager.running.insert(
            root_id,
            RunningTransfer {
                plan_id,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_id, 1);
        assert_eq!(
            manager.next_queued_position(),
            None,
            "child must wait while plan root is running"
        );
        manager.spawn_transfer_task(root_id, async move {
            panic!("simulated root job panic");
        });

        let join_result = manager
            .running_tasks
            .join_next()
            .await
            .expect("join set should yield panicked root");
        manager.handle_task_join_result(join_result).await;

        assert!(
            !manager.running.contains_key(&root_id),
            "panicked root job must be removed from running"
        );
        assert_eq!(
            manager.next_queued_position(),
            Some(0),
            "queued child must no longer be deadlocked after root panic"
        );

        let mut root_failed = false;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(
                event,
                AppEvent::TransferFailed(ref f) if f.transfer_id == root_id
            ) {
                root_failed = true;
            }
        }
        assert!(root_failed, "panicked root job must emit TransferFailed");

        // Now start and complete the unblocked child job.
        manager.start_queued().await;
        let child_join = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            manager.running_tasks.join_next(),
        )
        .await
        .expect("child job should finish")
        .expect("join set should yield child");
        manager.handle_task_join_result(child_join).await;

        assert!(manager.running.is_empty());
        assert!(manager.running_per_plan.is_empty());
        assert!(!manager.plan_root_jobs.contains_key(&plan_id));
        assert_eq!(
            std::fs::read_to_string(&child_dst).expect("read child dst"),
            "child-payload"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn panicking_planning_task_cleans_up_planning_plans_entry() {
        let (event_tx, _event_rx) = flume::bounded(32);
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, Arc::new(AtomicU64::new(1)), cm);

        let plan_id = TransferPlanId(889);
        manager.planning_plans.insert(
            plan_id,
            PlanningPlan {
                root_job_id: TransferId(8890),
                cancel: CancellationToken::new(),
                paused: false,
                cancelled_children: HashSet::new(),
                retry_command: dummy_start_command(),
            },
        );
        manager.spawn_planning_task(plan_id, async move {
            panic!("simulated planning task panic");
        });

        let join_result = manager
            .planning_tasks
            .join_next()
            .await
            .expect("join set should yield panicked planning task");
        manager.handle_planning_join_result(join_result).await;

        assert!(
            !manager.planning_plans.contains_key(&plan_id),
            "panicked planning task must clean up planning_plans"
        );
        assert!(manager.planning_task_ids.is_empty());
    }

    #[tokio::test]
    async fn panicking_transfer_task_with_channel_lease_releases_connection_channels() {
        let Some(server) = SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let connection = connect_test_server(&server).await;
        let (event_tx, event_rx) = flume::bounded(32);
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, Arc::new(AtomicU64::new(1)), cm);

        let plan_id = TransferPlanId(890);
        let transfer_id = TransferId(8901);
        manager.running.insert(
            transfer_id,
            RunningTransfer {
                plan_id,
                cancel: CancellationToken::new(),
                stop_reason: Arc::new(AtomicU8::new(STOP_REASON_NONE)),
            },
        );
        manager.running_per_plan.insert(plan_id, 1);

        let (_, lease) = connection.reserve_transfer_channel();
        assert_eq!(connection.active_channels(), 1);
        assert_eq!(connection.active_transfer_channels(), 1);

        manager.spawn_transfer_task(transfer_id, async move {
            let _lease = lease;
            panic!("simulated worker panic while holding channel lease");
        });

        let join_result = manager
            .running_tasks
            .join_next()
            .await
            .expect("join set should yield panicked task");
        manager.handle_task_join_result(join_result).await;

        assert!(manager.running.is_empty());
        assert!(manager.running_per_plan.is_empty());
        assert_eq!(
            connection.active_channels(),
            0,
            "channel lease must be released via RAII when transfer task panics"
        );
        assert_eq!(connection.active_transfer_channels(), 0);
        assert!(matches!(
            event_rx.try_recv(),
            Ok(AppEvent::TransferFailed(failure)) if failure.transfer_id == transfer_id
        ));
    }

    #[tokio::test]
    async fn cancelling_synthetic_root_after_planning_handoff_cancels_whole_plan() {
        let (event_tx, event_rx) = flume::bounded(64);
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, Arc::new(AtomicU64::new(1)), cm);

        let plan_id = TransferPlanId(941);
        let synthetic_root_id = TransferId(9410);
        let child_1_id = TransferId(9411);
        let child_2_id = TransferId(9412);

        manager.planning_plans.insert(
            plan_id,
            PlanningPlan {
                root_job_id: synthetic_root_id,
                cancel: CancellationToken::new(),
                paused: false,
                cancelled_children: HashSet::new(),
                retry_command: dummy_start_command(),
            },
        );

        // Planning finishes and enqueues child jobs with distinct IDs, removing
        // `plan_id` from `planning_plans`.
        manager
            .handle_planning_finished(PlanningFinished {
                plan_id,
                outcome: PlanningOutcome::Ready {
                    target: TransferTarget::LocalOnly,
                    jobs: vec![
                        dummy_job(child_1_id.0, TransferDirection::LocalCopy),
                        dummy_job(child_2_id.0, TransferDirection::LocalCopy),
                    ],
                },
            })
            .await;

        assert!(!manager.planning_plans.contains_key(&plan_id));
        assert_eq!(manager.pending.len(), 2);

        // An in-flight cancel targeting the synthetic planning root arrives
        // right after `handle_planning_finished`.
        manager
            .handle_test_request(TransferManagerRequest::Cancel {
                transfer_id: synthetic_root_id,
                plan_id: Some(plan_id),
            })
            .await;

        assert!(
            manager.pending.is_empty(),
            "cancelling the synthetic planning root after handoff must cancel all enqueued children"
        );
        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            vec![AppEvent::TransferPlanCancelled { plan_id }],
            "cancelling the synthetic root must emit TransferPlanCancelled"
        );
    }

    #[tokio::test]
    async fn cancelling_first_child_job_of_multi_file_plan_only_cancels_that_child() {
        let (event_tx, event_rx) = flume::bounded(64);
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, Arc::new(AtomicU64::new(1)), cm);

        let plan_id = TransferPlanId(942);
        let synthetic_root_id = TransferId(9420);
        let child_1_id = TransferId(9421);
        let child_2_id = TransferId(9422);

        manager.planning_plans.insert(
            plan_id,
            PlanningPlan {
                root_job_id: synthetic_root_id,
                cancel: CancellationToken::new(),
                paused: false,
                cancelled_children: HashSet::new(),
                retry_command: dummy_start_command(),
            },
        );

        manager
            .handle_planning_finished(PlanningFinished {
                plan_id,
                outcome: PlanningOutcome::Ready {
                    target: TransferTarget::LocalOnly,
                    jobs: vec![
                        dummy_job(child_1_id.0, TransferDirection::LocalCopy),
                        dummy_job(child_2_id.0, TransferDirection::LocalCopy),
                    ],
                },
            })
            .await;

        assert_eq!(manager.pending.len(), 2);

        // Cancelling the first child file job must cancel ONLY that child, not
        // the entire multi-file plan.
        manager
            .handle_test_request(TransferManagerRequest::Cancel {
                transfer_id: child_1_id,
                plan_id: Some(plan_id),
            })
            .await;

        assert_eq!(
            manager.pending.len(),
            1,
            "sibling child job must remain queued when only the first child is cancelled"
        );
        assert_eq!(manager.pending[0].job.id, child_2_id);
        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            vec![AppEvent::TransferSkipped {
                transfer_id: child_1_id
            }],
            "cancelling a single child must emit TransferSkipped, not TransferPlanCancelled"
        );
    }

    #[tokio::test]
    async fn renaming_conflicting_local_copy_root_updates_facts_and_rewrites_children() {
        let unique = std::env::temp_dir().join(format!(
            "macsftp-m5-root-rename-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let src_dir = unique.join("src").join("project");
        let src_sub = src_dir.join("sub");
        std::fs::create_dir_all(&src_sub).expect("create source tree");
        std::fs::write(src_dir.join("child.txt"), b"hello child").expect("write child.txt");
        std::fs::write(src_sub.join("nested.txt"), b"hello nested").expect("write nested.txt");

        let dest_parent = unique.join("dest");
        std::fs::create_dir_all(&dest_parent).expect("create dest parent");
        // Conflicting regular file at the root directory destination so directories_can_merge is false.
        let dest_root = dest_parent.join("project");
        std::fs::write(&dest_root, b"existing file").expect("write conflicting file");

        let (event_tx, event_rx) = flume::bounded(64);
        let next_conflict_id = Arc::new(AtomicU64::new(1));
        let cm = Arc::new(ConnectionManager::new());
        let mut manager = TransferManager::new_for_test(event_tx, next_conflict_id, cm);

        let plan_id = TransferPlanId(505);
        let make_local_job = |id: u64, src: &std::path::Path, dst: &std::path::Path| TransferJob {
            id: TransferId(id),
            direction: TransferDirection::LocalCopy,
            source: TransferEndpoint::Local(LocalPath::new(src.display().to_string())),
            destination: TransferEndpoint::Local(LocalPath::new(dst.display().to_string())),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::RenameAll(
                macsftp_core::RenameStrategy::AppendCopySuffix,
            ),
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };

        let jobs = vec![
            make_local_job(1, &src_dir, &dest_root),
            make_local_job(2, &src_dir.join("child.txt"), &dest_root.join("child.txt")),
            make_local_job(3, &src_sub, &dest_root.join("sub")),
            make_local_job(
                4,
                &src_sub.join("nested.txt"),
                &dest_root.join("sub").join("nested.txt"),
            ),
        ];

        manager
            .enqueue(
                TransferTarget::LocalOnly,
                plan_id,
                jobs,
                true,
                None,
                &HashSet::new(),
            )
            .await;
        manager.start_queued().await;

        let (req_tx, req_rx) = flume::bounded(8);
        let manager_task = tokio::spawn(manager.run(req_rx));

        // Wait for all 4 jobs to reach a terminal event.
        let mut completed = 0usize;
        let mut failed = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while completed + failed.len() < 4 {
                match event_rx.recv_async().await.expect("event channel open") {
                    AppEvent::TransferCompleted { .. } => completed += 1,
                    AppEvent::TransferFailed(failure) => failed.push(failure),
                    _ => {}
                }
            }
        })
        .await
        .expect("all 4 jobs should reach terminal state");

        std::mem::drop(req_tx);
        let _ = manager_task.await;

        assert!(
            failed.is_empty(),
            "no job in renamed root plan should fail: {failed:?}"
        );
        assert_eq!(completed, 4, "all 4 jobs should complete");
        assert_eq!(
            std::fs::read(&dest_root).expect("original conflicting file preserved"),
            b"existing file"
        );
        let renamed_root = dest_parent.join("project (copy)");
        assert_eq!(
            std::fs::read(renamed_root.join("child.txt")).expect("renamed child.txt"),
            b"hello child"
        );
        assert_eq!(
            std::fs::read(renamed_root.join("sub").join("nested.txt")).expect("renamed nested.txt"),
            b"hello nested"
        );

        let _ = std::fs::remove_dir_all(&unique);
    }

    #[test]
    fn rewrite_destination_prefix_is_component_aware() {
        let old_local = TransferEndpoint::Local(LocalPath::new("/tmp/dest/project"));
        let new_local = TransferEndpoint::Local(LocalPath::new("/tmp/dest/project (copy)"));
        assert_eq!(
            rewrite_destination_prefix(
                &TransferEndpoint::Local(LocalPath::new("/tmp/dest/project/a/b.txt")),
                &old_local,
                &new_local,
            ),
            Some(TransferEndpoint::Local(LocalPath::new(
                "/tmp/dest/project (copy)/a/b.txt"
            )))
        );
        assert_eq!(
            rewrite_destination_prefix(
                &TransferEndpoint::Local(LocalPath::new("/tmp/dest/project2/a.txt")),
                &old_local,
                &new_local,
            ),
            None,
            "sibling path sharing string prefix must not be rewritten"
        );

        let old_remote = TransferEndpoint::Remote(RemotePath::new("/srv/project"));
        let new_remote = TransferEndpoint::Remote(RemotePath::new("/srv/project (copy)"));
        assert_eq!(
            rewrite_destination_prefix(
                &TransferEndpoint::Remote(RemotePath::new("/srv/project/sub/c.txt")),
                &old_remote,
                &new_remote,
            ),
            Some(TransferEndpoint::Remote(RemotePath::new(
                "/srv/project (copy)/sub/c.txt"
            )))
        );
        assert_eq!(
            rewrite_destination_prefix(
                &TransferEndpoint::Remote(RemotePath::new("/srv/project2/c.txt")),
                &old_remote,
                &new_remote,
            ),
            None
        );
    }
}
