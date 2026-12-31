//! SDK 运行跟踪与终态后的取证交接。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::{BusReceiver, RunTarget};

pub(super) enum StartNotice {
    Target(oneshot::Sender<RunTarget>),
    Tracked { started: oneshot::Sender<TrackedRun>, verify: bool },
}

pub struct TrackedRun {
    pub target: RunTarget,
    pub events: BusReceiver,
    pub finished: oneshot::Receiver<Option<VerificationOffer>>,
}

pub(super) struct FinishNotice {
    pub finished: oneshot::Sender<Option<VerificationOffer>>,
    pub workspace: Option<PathBuf>,
    pub run_id: uuid::Uuid,
    pub generation: u64,
}

pub struct VerificationOffer {
    workspace: PathBuf,
    deadline: Instant,
    claimed_or_expired: Arc<AtomicBool>,
    release: oneshot::Sender<()>,
    run_id: uuid::Uuid,
    generation: u64,
}

/// 保持下一轮等待，直到验证结束或调用方释放守卫。
pub struct VerificationGuard {
    workspace: PathBuf,
    _release: oneshot::Sender<()>,
    run_id: uuid::Uuid,
    generation: u64,
}

impl VerificationGuard {
    pub fn workspace(&self) -> &std::path::Path {
        &self.workspace
    }

    pub fn run_id(&self) -> uuid::Uuid {
        self.run_id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl VerificationOffer {
    pub fn claim(self) -> Option<VerificationGuard> {
        if Instant::now() >= self.deadline || self.claimed_or_expired.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(VerificationGuard {
            workspace: self.workspace,
            _release: self.release,
            run_id: self.run_id,
            generation: self.generation,
        })
    }
}

impl FinishNotice {
    pub(super) async fn complete(self) {
        self.complete_with_timeout(Duration::from_secs(5)).await;
    }

    async fn complete_with_timeout(self, timeout: Duration) {
        let Some(workspace) = self.workspace else {
            let _ = self.finished.send(None);
            return;
        };
        let claimed_or_expired = Arc::new(AtomicBool::new(false));
        let (release, mut released) = oneshot::channel();
        let deadline = Instant::now() + timeout;
        let offer = VerificationOffer {
            workspace,
            deadline,
            claimed_or_expired: claimed_or_expired.clone(),
            release,
            run_id: self.run_id,
            generation: self.generation,
        };
        if self.finished.send(Some(offer)).is_err() {
            return;
        }
        tokio::select! {
            biased;
            _ = &mut released => {}
            _ = tokio::time::sleep_until(deadline) => {
                if claimed_or_expired.swap(true, Ordering::AcqRel) {
                    let _ = released.await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice() -> (FinishNotice, oneshot::Receiver<Option<VerificationOffer>>) {
        let (finished, rx) = oneshot::channel();
        (
            FinishNotice { finished, workspace: Some(PathBuf::from(".")), run_id: uuid::Uuid::now_v7(), generation: 1 },
            rx,
        )
    }

    #[tokio::test]
    async fn expired_offer_cannot_claim_workspace() {
        let (notice, rx) = notice();
        notice.complete_with_timeout(Duration::ZERO).await;
        assert!(rx.await.unwrap().unwrap().claim().is_none());
    }

    #[tokio::test]
    async fn dropping_caller_releases_pending_verification() {
        let (notice, rx) = notice();
        drop(rx);
        notice.complete().await;

        let (notice, rx) = self::notice();
        let done = tokio::spawn(notice.complete());
        drop(rx.await.unwrap());
        tokio::time::timeout(Duration::from_secs(1), done).await.unwrap().unwrap();
    }
}
