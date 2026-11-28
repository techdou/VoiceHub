use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, MutexGuard};

pub(super) const PAGE_GONE: &str = "the page that started this session is gone";

/// Serializes publication and cleanup for one provider. An in-flight open keeps its original
/// page epoch while waiting on the network, without holding the provider lock.
pub(super) struct PageStreamSession {
    owner: Mutex<Option<u64>>,
}

impl PageStreamSession {
    pub(super) const fn new() -> Self {
        Self { owner: Mutex::const_new(None) }
    }

    pub(super) async fn lock_current(
        &self,
        epoch: u64,
        page_epoch: &AtomicU64,
    ) -> Option<MutexGuard<'_, Option<u64>>> {
        let owner = self.owner.lock().await;
        (page_epoch.load(Ordering::SeqCst) == epoch).then_some(owner)
    }

    pub(super) async fn close_through(&self, epoch: u64, cleanup: impl Future<Output = ()>) {
        let mut owner = self.owner.lock().await;
        if owner.is_some_and(|active_epoch| active_epoch <= epoch) {
            cleanup.await;
            *owner = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;

    #[tokio::test]
    async fn an_open_waiting_to_publish_cannot_take_the_next_page_epoch() {
        let page_epoch = AtomicU64::new(1);
        let session = PageStreamSession::new();
        let busy = session.lock_current(1, &page_epoch).await.unwrap();
        let mut opening = std::pin::pin!(session.lock_current(1, &page_epoch));
        assert!(matches!(futures_util::poll!(&mut opening), Poll::Pending));

        page_epoch.store(2, Ordering::SeqCst);
        drop(busy);

        assert!(opening.await.is_none());
        assert!(session.lock_current(2, &page_epoch).await.is_some());
    }

    #[tokio::test]
    async fn crash_cleanup_waits_for_publication_and_only_closes_expired_owners() {
        let page_epoch = AtomicU64::new(1);
        let session = PageStreamSession::new();
        let mut publishing = session.lock_current(1, &page_epoch).await.unwrap();

        page_epoch.store(2, Ordering::SeqCst);
        let mut closed = false;
        {
            let mut cleanup = std::pin::pin!(session.close_through(1, async { closed = true }));
            assert!(matches!(futures_util::poll!(&mut cleanup), Poll::Pending));
            *publishing = Some(1);
            drop(publishing);
            cleanup.await;
        }
        assert!(closed);

        let mut new_owner = session.lock_current(2, &page_epoch).await.unwrap();
        assert_eq!(*new_owner, None);
        *new_owner = Some(2);
        drop(new_owner);
        session.close_through(1, async { panic!("an old page cannot close the new session") }).await;
        assert_eq!(*session.lock_current(2, &page_epoch).await.unwrap(), Some(2));
    }
}
