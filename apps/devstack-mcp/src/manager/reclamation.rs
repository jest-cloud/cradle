//! Inspect the same holds as automatic sleep. Never queue behind another
//! checkout's state while holding the requesting checkout's mutex.
use super::*;
use crate::admission::Quote;

impl Entry {
    fn candidates(&self) -> Vec<Arc<Entry>> {
        let Some(entries) = self.peers.upgrade() else {
            return vec![];
        };
        let Ok(entries) = entries.try_lock() else {
            return vec![];
        };
        let mut candidates = entries
            .values()
            .filter(|e| {
                !Arc::ptr_eq(&self.route, &e.route)
                    && e.state.try_lock().is_ok_and(|mut s| e.eligible(&mut s))
            })
            .cloned()
            .collect::<Vec<_>>();
        candidates.sort_by_key(|e| e.route.activity.load(SeqCst));
        candidates
    }

    fn eligible(&self, s: &mut State) -> bool {
        s.prune();
        !self.route.closed.load(SeqCst)
            && s.idle(
                now() - self.route.activity.load(SeqCst),
                self.route.requests.load(SeqCst),
            )
    }

    // Close the gate before the last activity/traffic check: a request that
    // saw a nonzero port has already incremented the request counter.
    pub(super) fn claim_idle(&self, s: &mut State) -> bool {
        if !self.eligible(s) {
            return false;
        }
        let port = self.route.port.swap(0, SeqCst);
        s.state = "stopping".into();
        if self.route.requests.load(SeqCst) > 0
            || now() - self.route.activity.load(SeqCst) < 900
            || self.save(s).is_err()
        {
            s.state = "ready".into();
            self.route.port.store(port, SeqCst);
            return false;
        }
        true
    }

    pub(super) async fn quote(&self, sleeping: bool, reserve: bool, private: &[String]) -> Quote {
        let quote = self.fit(sleeping, reserve, private).await;
        // Idle work made what room it could. Short memory is only an estimate,
        // so say so and start anyway.
        if reserve && quote.blocked.is_none() && quote.short.is_some() {
            let p = &self.route.p;
            return self.pool.admission.admit(p, sleeping, private).await;
        }
        quote
    }

    async fn fit(&self, sleeping: bool, reserve: bool, private: &[String]) -> Quote {
        let admission = &self.pool.admission;
        let p = &self.route.p;
        let mut quote = admission.quote(p, sleeping, reserve, private).await;
        if !quote.reclaimable {
            return quote;
        }
        if !reserve {
            // A plan cannot stop anything. Project only the private part
            // because a shared provider remains charged during grace.
            let idle = self
                .candidates()
                .iter()
                .map(|e| e.route.p.env())
                .collect::<Vec<_>>();
            if !idle.is_empty() {
                return admission.project(p, sleeping, private, &idle).await;
            }
            return quote;
        }
        // Do not block a request behind a concurrent launch. Keep a new
        // build out until the updated reservation has been decided.
        let _turn = match self.pool.try_reclaim().await {
            Ok(Some(turn)) => turn,
            // Another start has the engine. This one waits for it later, unless
            // something else is in the way. Say what that is.
            Ok(None) => return quote,
            Err(_) => {
                quote.blocked = Some(
                    "Could not verify a retained provider. Review its ownership before retrying."
                        .into(),
                );
                return quote;
            }
        };
        // Even when nothing expired, a concurrent build may have just
        // finished, releasing its temporary allowance.
        quote = admission.quote(p, sleeping, true, private).await;
        for candidate in self.candidates() {
            if !quote.reclaimable {
                break;
            }
            if !candidate
                .state
                .try_lock()
                .is_ok_and(|mut s| candidate.claim_idle(&mut s))
            {
                continue;
            }
            if candidate.sleep().await.is_err() {
                quote.blocked = Some(
                    "Could not verify idle shutdown. Review the failed environment before retrying."
                        .into(),
                );
                return quote;
            }
            quote = admission.quote(p, sleeping, true, private).await;
        }
        quote
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        admission::Limits,
        preview::testing::{VITE_PING, follow_tokio_clock, head, pending, project},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn add(hub: &Hub, key: &str, age: i64) -> Arc<Entry> {
        let mut p = project("test.localhost");
        p.identity = key.repeat(32);
        let mut s = State::new();
        if age > 0 {
            s.state = "ready".into();
            s.activity = now() - age;
            hub.pool.admission.restore(&p, &[]).await;
        }
        let e = Entry::new(p.clone(), hub, s);
        hub.entries.lock().await.insert(p.env(), e.clone());
        e
    }

    #[tokio::test]
    async fn an_open_socket_allows_sleep_until_someone_uses_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        // A dev server's live reload, a chat and a page driven by the server.
        for line in ["GET /?token=abc", "GET /_next/webpack-hmr", "GET /live"] {
            let entry = add(&hub, "a", 1200).await;
            let route = &entry.route;
            route.missing.store(false, SeqCst);
            let mut s = entry.state.lock().await;
            let quiet = s.activity;
            let (mut client, mut backend) = pending(route, line, &VITE_PING[..5]).await;
            assert!(!entry.claim_idle(&mut s), "handshake still in flight");
            backend
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\
                      Upgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
                )
                .await?;
            assert!(head(&mut client).await.starts_with("HTTP/1.1 101"));
            let mut send = async |frame: &[u8]| -> Result<()> {
                client.write_all(frame).await?;
                let mut received = vec![0; frame.len()];
                backend.read_exact(&mut received).await?;
                assert_eq!(received, frame);
                // The server's own messages never count.
                backend.write_all(b"\x81\x02ok").await?;
                let mut reply = [0; 4];
                client.read_exact(&mut reply).await?;
                assert_eq!(&reply, b"\x81\x02ok");
                Ok(())
            };
            // Idle tabs keep sending the same messages. A zero mask keeps the
            // payload readable here.
            let ping = b"\x81\x8f\0\0\0\0{\"type\":\"ping\"}";
            send(ping).await?;
            route.activity.store(quiet, SeqCst);
            for _ in 0..3 {
                send(ping).await?;
            }
            assert_eq!(route.activity.load(SeqCst), quiet, "{line}");
            let mut idle = State::new();
            idle.state = "ready".into();
            idle.activity = quiet;
            assert!(entry.eligible(&mut idle), "{line} only sent heartbeats");
            send(b"\x81\x90\0\0\0\0{\"event\":\"save\"}").await?;
            assert!(route.activity.load(SeqCst) > quiet, "{line}");
            assert!(!entry.claim_idle(&mut s), "{line} was just used");
        }
        Ok(())
    }

    #[tokio::test]
    async fn streaming_responses_still_block_sleep_even_on_a_failed_upgrade() -> Result<()> {
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        let entry = add(&hub, "a", 1200).await;
        entry.route.missing.store(false, SeqCst);
        let mut s = entry.state.lock().await;
        for headers in [&[][..], &VITE_PING[..5]] {
            let (mut client, mut backend) =
                pending(&entry.route, "GET /_next/webpack-hmr", headers).await;
            backend
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na")
                .await?;
            assert!(head(&mut client).await.starts_with("HTTP/1.1 200"));
            assert_eq!(client.read_u8().await?, b'a');
            entry.route.activity.store(now() - 1200, SeqCst);
            assert!(!entry.claim_idle(&mut s));
            backend.write_all(b"b").await?;
            assert_eq!(client.read_u8().await?, b'b');
            assert!(entry.eligible(&mut s));
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn plan_only_projects_idle_credit_and_start_reclaims_oldest_first() -> Result<()> {
        follow_tokio_clock();
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        let oldest = add(&hub, "a", 1200).await;
        let newer = add(&hub, "b", 1000).await;
        let target = add(&hub, "c", 0).await;
        Limits {
            environments: 2,
            workload_mib: 3500,
            ..Limits::default()
        }
        .save(root.path())?;
        let preview = target.quote(false, false, &[]).await;
        assert!(preview.blocked.is_none());
        assert_eq!(oldest.state.lock().await.state, "ready");
        assert_eq!(hub.pool.admission.remaining().await, Some(700));
        let start = target.quote(false, true, &[]).await;
        assert!(start.blocked.is_none());
        assert_eq!(oldest.state.lock().await.state, "sleeping");
        assert_eq!(newer.state.lock().await.state, "ready");
        assert_eq!(hub.pool.admission.remaining().await, Some(188));
        Ok(())
    }
    #[tokio::test(start_paused = true)]
    async fn busy_engine_does_not_queue_or_drain_a_peer() {
        follow_tokio_clock();
        let root = tempfile::tempdir().unwrap();
        let hub = Hub::new(root.path().into()).await.unwrap();
        let idle = add(&hub, "a", 1200).await;
        let target = add(&hub, "b", 0).await;
        Limits {
            environments: 1,
            workload_mib: 3500,
            ..Limits::default()
        }
        .save(root.path())
        .unwrap();
        let turn = hub.pool.try_reclaim().await.unwrap().unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), target.quote(false, true, &[]))
            .await
            .unwrap();
        let reason = result.blocked.unwrap();
        assert!(reason.contains("limit of 1 active"), "{reason}");
        assert_eq!(idle.state.lock().await.state, "ready");
        // Short memory during another start is no reason to refuse.
        Limits {
            workload_mib: 256,
            ..Limits::default()
        }
        .save(root.path())
        .unwrap();
        let result = target.quote(false, true, &[]).await;
        assert!(result.blocked.is_none() && result.short.is_some());
        drop(turn);
        assert_eq!(idle.state.lock().await.state, "ready");
    }

    #[tokio::test(start_paused = true)]
    async fn pressure_shift_rechecks_deficit_and_protects_active_work() -> Result<()> {
        follow_tokio_clock();
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        let requester = add(&hub, "c", 0).await;
        let pinned = add(&hub, "b", 1300).await;
        pinned.state.lock().await.pinned = true;
        let idle = add(&hub, "a", 1200).await;
        assert!(requester.quote(false, false, &[]).await.blocked.is_none());
        Limits {
            environments: 3,
            workload_mib: 3000,
            ..Limits::default()
        }
        .save(root.path())?;
        hub.pool.admission.critical.store(true, SeqCst);
        let blocked = requester.quote(false, true, &[]).await.blocked.unwrap();
        assert!(blocked.contains("critical"), "{blocked}");
        assert_eq!(pinned.state.lock().await.state, "ready");
        assert_eq!(idle.state.lock().await.state, "sleeping");
        assert_eq!(hub.pool.admission.remaining().await, Some(1600));
        hub.pool.admission.critical.store(false, SeqCst);
        // Still 312 MiB short of the budget. It starts anyway.
        let start = requester.quote(false, true, &[]).await;
        assert!(start.blocked.is_none() && start.short.is_some());
        assert_eq!(hub.pool.admission.remaining().await, Some(0));
        assert_eq!(pinned.state.lock().await.state, "ready");
        Ok(())
    }
    #[tokio::test(start_paused = true)]
    async fn activity_and_each_hold_are_rechecked_at_drain() -> Result<()> {
        follow_tokio_clock();
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        let candidate = add(&hub, "d", 900).await;
        let mut s = candidate.state.lock().await;
        assert!(candidate.eligible(&mut s));
        s.start_review();
        assert!(!candidate.claim_idle(&mut s));
        s.review = 0;
        s.leases.insert(
            "lease".into(),
            Lease {
                owner: "codex".into(),
                end: now() + 1,
            },
        );
        assert!(!candidate.claim_idle(&mut s));
        s.leases.clear();
        s.job("codex", "check");
        assert!(!candidate.claim_idle(&mut s));
        s.finish(true, "complete");
        candidate.route.requests.store(1, SeqCst);
        assert!(!candidate.claim_idle(&mut s));
        candidate.route.activity.store(now(), SeqCst);
        candidate.route.requests.store(0, SeqCst);
        assert!(!candidate.claim_idle(&mut s));
        Ok(())
    }
}
