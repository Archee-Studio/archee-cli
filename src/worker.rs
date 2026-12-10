use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{Notify, watch};

use crate::api::{ApiError, Client};
use crate::journal::{Journal, JournalReceipt};
use crate::models::{ClaimedAssignment, OperationEnvelope, OperationResult};
use crate::operations::execute;
use crate::output::{CliError, EXIT_AUTH, EXIT_USAGE};
use crate::platform::Signals;
use crate::rfc3339::epoch_seconds;
use crate::state::{
    StoredCredential, ensure_outside, instance_id, load_credential, save_credential, state_root,
    workdir_id,
};

const POLL: Duration = Duration::from_secs(2);
const IDLE_POLL: Duration = Duration::from_secs(5);
const BACKOFF_CEILING: Duration = Duration::from_secs(30);
const HEARTBEAT: Duration = Duration::from_secs(15);
const IDLE_RELEASE: Duration = Duration::from_secs(30);
const FEED_WAIT_SECONDS: u32 = 10;

pub(crate) trait OutpostTransport: Send + Sync {
    async fn register(&self, workdir_id: &str) -> Result<(), ApiError>;
    fn heartbeat(&self) -> impl std::future::Future<Output = Result<(), ApiError>> + Send;
    async fn assignments(&self) -> Result<Vec<crate::models::AssignmentListing>, ApiError>;
    async fn claim(&self, assignment_id: &str) -> Result<ClaimedAssignment, ApiError>;
    async fn feed(
        &self,
        lease: &ClaimedAssignment,
        after: i64,
        wait_seconds: u32,
    ) -> Result<Vec<OperationEnvelope>, ApiError>;
    fn renew(
        &self,
        lease: &ClaimedAssignment,
    ) -> impl std::future::Future<Output = Result<(), ApiError>> + Send;
    async fn start(
        &self,
        lease: &ClaimedAssignment,
        operation_id: &str,
        project_id: Option<&str>,
    ) -> Result<(), ApiError>;
    async fn result(
        &self,
        lease: &ClaimedAssignment,
        operation_id: &str,
        status: &str,
        result: &OperationResult,
        project_id: Option<&str>,
    ) -> Result<crate::models::OperationAck, ApiError>;
    async fn release(&self, lease: &ClaimedAssignment) -> Result<(), ApiError>;
}

#[derive(Debug, Clone, Copy)]
struct WorkerTimings {
    poll: Duration,
    idle_poll: Duration,
    backoff_ceiling: Duration,
    heartbeat: Duration,
    idle_release: Duration,
    feed_wait_seconds: u32,
}

impl Default for WorkerTimings {
    fn default() -> Self {
        Self {
            poll: POLL,
            idle_poll: IDLE_POLL,
            backoff_ceiling: BACKOFF_CEILING,
            heartbeat: HEARTBEAT,
            idle_release: IDLE_RELEASE,
            feed_wait_seconds: FEED_WAIT_SECONDS,
        }
    }
}

fn expired(lease: &ClaimedAssignment) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    // An unreadable expiry counts as expired: never act under a lease we cannot judge.
    epoch_seconds(&lease.expires_at).is_none_or(|at| at <= now)
}

#[derive(Debug)]
struct Shared<T: OutpostTransport> {
    transport: T,
    timings: WorkerTimings,
    draining: watch::Sender<bool>,
    lease_lost: watch::Sender<bool>,
    lease: Mutex<Option<ClaimedAssignment>>,
    credential_lost: std::sync::atomic::AtomicBool,
}

impl<T: OutpostTransport> Shared<T> {
    fn set_lease(&self, lease: Option<ClaimedAssignment>) {
        *self.lease.lock().unwrap_or_else(PoisonError::into_inner) = lease;
    }

    fn current_lease(&self) -> Option<ClaimedAssignment> {
        self.lease
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn lose_lease(&self, reason: &str) {
        eprintln!("{reason}: stopping active work");
        self.set_lease(None);
        self.lease_lost.send_replace(true);
    }

    async fn renew(&self) {
        let Some(lease) = self.current_lease() else {
            return;
        };
        if expired(&lease) {
            self.lose_lease("lease expired");
            return;
        }
        match self.transport.renew(&lease).await {
            Ok(()) => {}
            Err(ApiError::Status {
                status: 401 | 403 | 404,
                detail,
            }) => self.lose_lease(&format!("lease lost ({detail})")),
            Err(_) if expired(&lease) => self.lose_lease("lease expired"),
            Err(error) => eprintln!("lease renewal failed, retrying: {}", CliError::from(error)),
        }
    }

    async fn heartbeat_loop(self: Arc<Self>) {
        let mut draining = self.draining.subscribe();
        loop {
            match self.transport.heartbeat().await {
                Ok(()) => {}
                Err(ApiError::Status { status: 401, .. }) => {
                    eprintln!("worker credential rejected; shutting down");
                    self.credential_lost
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.draining.send_replace(true);
                    self.lose_lease("credential rejected");
                }
                // Transient: the next beat retries; the lease expires server-side if it persists.
                Err(error) => eprintln!("heartbeat failed, retrying: {}", CliError::from(error)),
            }
            self.renew().await;
            if tokio::time::timeout(self.timings.heartbeat, draining.wait_for(|set| *set))
                .await
                .is_ok()
            {
                return;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainOutcome {
    Drained,
    Forced,
}

struct Runtime<T: OutpostTransport> {
    shared: Arc<Shared<T>>,
    forced: Arc<Notify>,
    folder: PathBuf,
    journals: PathBuf,
    // A mutation whose start survived but whose result did not is never re-run.
    refused: HashSet<String>,
}

impl<T: OutpostTransport + 'static> Runtime<T> {
    fn draining(&self) -> bool {
        *self.shared.draining.borrow()
    }

    async fn nap(&self, length: Duration) {
        let mut draining = self.shared.draining.subscribe();
        // Elapsing is the normal outcome; either way the caller re-checks draining.
        let _waited = tokio::time::timeout(length, draining.wait_for(|set| *set)).await;
    }

    async fn run(&mut self, workdir: &str) -> Result<DrainOutcome, CliError> {
        self.shared.transport.register(workdir).await?;
        let beat = tokio::spawn(Arc::clone(&self.shared).heartbeat_loop());
        eprintln!(
            "serving {} (outbound only; Ctrl-C drains)",
            self.folder.display()
        );
        let forced = Arc::clone(&self.forced);
        let outcome = tokio::select! {
            outcome = self.serve_until_drained() => outcome.map(|()| DrainOutcome::Drained),
            () = forced.notified() => Ok(DrainOutcome::Forced),
        };
        beat.abort();
        let outcome = outcome?;
        if self
            .shared
            .credential_lost
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(CliError::new(
                "unauthorized",
                "worker credential was rejected; register again",
            )
            .exit(EXIT_AUTH));
        }
        Ok(outcome)
    }

    async fn serve_until_drained(&mut self) -> Result<(), CliError> {
        let mut backoff = Duration::from_secs(1);
        while !self.draining() {
            let served = match self.serve_available().await {
                Ok(served) => {
                    backoff = Duration::from_secs(1);
                    served
                }
                Err(Failure::Local(error)) => return Err(error),
                // A lost network or a 5xx is waited out, not fatal.
                Err(Failure::Api(ApiError::Network(detail))) => {
                    eprintln!("connection lost ({detail}), retrying");
                    self.nap(backoff).await;
                    backoff = (backoff * 2).min(self.shared.timings.backoff_ceiling);
                    true
                }
                Err(Failure::Api(ApiError::Status {
                    status: 500 | 502 | 503 | 504,
                    ..
                })) => {
                    self.nap(backoff).await;
                    backoff = (backoff * 2).min(self.shared.timings.backoff_ceiling);
                    true
                }
                Err(Failure::Api(ApiError::Status {
                    status: 403 | 404,
                    detail,
                })) => {
                    eprintln!("lease moved on: {detail}");
                    false
                }
                Err(Failure::Api(error)) => return Err(error.into()),
            };
            if !served {
                self.nap(self.shared.timings.idle_poll).await;
            }
        }
        Ok(())
    }

    async fn serve_available(&mut self) -> Result<bool, Failure> {
        let pending = self.shared.transport.assignments().await?;
        let mut served = false;
        for listing in pending {
            if self.draining() {
                break;
            }
            let lease = self.shared.transport.claim(&listing.assignment_id).await?;
            eprintln!(
                "claimed assignment {} (fence {})",
                lease.assignment_id, lease.fence_token
            );
            self.shared.lease_lost.send_replace(false);
            self.shared.set_lease(Some(lease.clone()));
            let outcome = self.serve_lease(&lease).await;
            self.shared.set_lease(None);
            outcome?;
            served = true;
        }
        Ok(served)
    }

    async fn serve_lease(&mut self, lease: &ClaimedAssignment) -> Result<(), Failure> {
        let journal = Journal::open(&self.journals, &lease.assignment_id)?;
        for record in journal.unacknowledged_results()? {
            self.repost(&journal, lease, &record).await?;
        }
        for operation_id in journal.interrupted()? {
            eprintln!(
                "operation {operation_id} may already have executed; refusing to re-run it (needs an UNKNOWN resolution on the server)"
            );
            self.refused.insert(operation_id);
        }
        let mut after = 0;
        let mut idle = Duration::ZERO;
        while !self.draining() {
            if *self.shared.lease_lost.borrow() {
                eprintln!(
                    "assignment {} lease lost; returning it",
                    lease.assignment_id
                );
                return Ok(());
            }
            let batch = self
                .shared
                .transport
                .feed(lease, after, self.shared.timings.feed_wait_seconds)
                .await?;
            if let Some(last) = batch.last() {
                idle = Duration::ZERO;
                after = last.seq;
                for envelope in &batch {
                    self.execute(lease, &journal, envelope).await?;
                }
                continue;
            }
            let timings = self.shared.timings;
            self.nap(timings.poll.min(timings.idle_release.saturating_sub(idle)))
                .await;
            idle += timings.poll;
            if idle >= timings.idle_release && !self.draining() {
                self.shared.transport.release(lease).await?;
                eprintln!(
                    "released assignment {} after {} s idle",
                    lease.assignment_id,
                    idle.as_secs()
                );
                return Ok(());
            }
        }
        if let Err(error) = self.shared.transport.release(lease).await {
            eprintln!(
                "could not release the lease while draining: {}",
                CliError::from(error)
            );
        }
        Ok(())
    }

    async fn execute(
        &mut self,
        lease: &ClaimedAssignment,
        journal: &Journal,
        envelope: &OperationEnvelope,
    ) -> Result<(), Failure> {
        let id = envelope.operation_id.as_str();
        if self.refused.contains(id) {
            return Ok(());
        }
        journal.received(id, envelope.seq)?;
        let project_id = envelope.project_id.as_deref();
        self.shared.transport.start(lease, id, project_id).await?;
        journal.started(id)?;
        eprintln!("op {id} seq={}", envelope.seq);
        let cancel = self.shared.lease_lost.subscribe();
        let outcome = execute(&self.folder, &envelope.payload, cancel).await;
        if *self.shared.lease_lost.borrow() && !self.draining() {
            // The lease moved on mid-run: the subprocess is dead and the receipt stays UNKNOWN.
            eprintln!("op {id} aborted: assignment lease lost");
            return Ok(());
        }
        let (status, result) = match outcome {
            Ok(result) => ("succeeded", result),
            Err(failure) => {
                eprintln!("op {id} failed: {}", failure.0);
                ("failed", OperationResult::Failure { error: failure.0 })
            }
        };
        journal.terminal(id, status, &result)?;
        self.shared
            .transport
            .result(lease, id, status, &result, project_id)
            .await?;
        journal.acknowledged(id)?;
        Ok(())
    }

    async fn repost(
        &mut self,
        journal: &Journal,
        lease: &ClaimedAssignment,
        record: &JournalReceipt,
    ) -> Result<(), Failure> {
        let id = record.operation_id.as_str();
        match self
            .shared
            .transport
            .result(lease, id, &record.receipt_status, &record.result, None)
            .await
        {
            Ok(ack) => {
                eprintln!("op {id} receipt {} acknowledged", ack.receipt_status);
                journal.acknowledged(id)?;
            }
            Err(ApiError::Status {
                status: 403 | 404 | 409,
                detail,
            }) => {
                eprintln!("reposting {id} refused: {detail}");
                journal.acknowledged(id)?; // the server moved on; never re-run
                self.refused.insert(id.to_owned());
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
}

#[derive(Debug)]
enum Failure {
    Api(ApiError),
    Local(CliError),
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<CliError> for Failure {
    fn from(error: CliError) -> Self {
        Self::Local(error)
    }
}

fn drain_on_signals(
    draining: watch::Sender<bool>,
    lease_lost: watch::Sender<bool>,
    forced: Arc<Notify>,
) -> Result<(), CliError> {
    let fail = |e: std::io::Error| CliError::io("could not watch for signals", &e);
    let mut signals = Signals::new().map_err(fail)?;
    tokio::spawn(async move {
        let mut presses = 0;
        loop {
            signals.recv().await;
            if presses == 0 {
                eprintln!("disconnecting after the running command; press Ctrl-C again to stop it");
                draining.send_replace(true);
            } else if presses == 1 {
                lease_lost.send_replace(true);
            } else {
                forced.notify_one();
            }
            presses += 1;
        }
    });
    Ok(())
}

pub(crate) fn served_folder(workdir: &str) -> Result<PathBuf, CliError> {
    let folder = dunce::canonicalize(workdir)
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| {
            CliError::new("usage", format!("{workdir} is not a directory")).exit(EXIT_USAGE)
        })?;
    ensure_outside(&folder, &state_root()?)?;
    Ok(folder)
}

pub(crate) async fn enroll(
    url: &str,
    outpost: &str,
    reference: &str,
    folder: &Path,
) -> Result<StoredCredential, CliError> {
    let exchange = Client::new(url, None)?
        .exchange(reference, &instance_id(outpost)?, &workdir_id(folder)?)
        .await?;
    let credential = StoredCredential {
        base_url: url.to_owned(),
        worker_token: exchange.worker_token,
        outpost_id: exchange.outpost_id,
        folder: Some(folder.to_string_lossy().into_owned()),
    };
    save_credential(&exchange.outpost_name, &credential)?;
    eprintln!("registered outpost {}", exchange.outpost_name);
    Ok(credential)
}

#[cfg(test)]
mod tests;

pub(crate) async fn start(outpost: &str, workdir: &str) -> Result<(), CliError> {
    let folder = served_folder(workdir)?;
    let state = state_root()?;
    let identity = workdir_id(&folder)?;
    let stored = load_credential(outpost)?;
    stored.ensure_serves(outpost, &folder)?;
    let client = Client::new(&stored.base_url, Some(&stored.worker_token))?;
    let (draining, _) = watch::channel(false);
    let (lease_lost, _) = watch::channel(false);
    let forced = Arc::new(Notify::new());
    drain_on_signals(draining.clone(), lease_lost.clone(), Arc::clone(&forced))?;
    let shared = Arc::new(Shared {
        transport: client,
        timings: WorkerTimings::default(),
        draining,
        lease_lost,
        lease: Mutex::new(None),
        credential_lost: std::sync::atomic::AtomicBool::new(false),
    });
    let mut runtime = Runtime {
        shared,
        forced,
        folder,
        journals: state.join("journal"),
        refused: HashSet::new(),
    };
    let outcome = runtime.run(&identity).await?;
    finish(outcome)
}

/// A forced stop (a third signal) ends the process like an interrupted command, quietly.
fn finish(outcome: DrainOutcome) -> Result<(), CliError> {
    match outcome {
        DrainOutcome::Forced => Err(CliError::silent(130)),
        DrainOutcome::Drained => Ok(()),
    }
}
