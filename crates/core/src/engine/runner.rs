use std::sync::Arc;
use std::time::Duration;

use crate::Studio;

/// Background executor. Holds the lease while it lives; another process sharing the database
/// (GUI + `mcp`) only queues work and reads results until the lease frees up.
pub fn spawn_runner(studio: Arc<Studio>) -> std::thread::JoinHandle<()> {
    let holder = format!(
        "{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_millis()
    );
    std::thread::Builder::new()
        .name("studio-runner".into())
        .spawn(move || {
            let mut holding = false;
            loop {
                match studio.acquire_lease(&holder) {
                    Ok(true) => {
                        if !holding {
                            holding = true;
                            match studio.recover() {
                                Ok((q, i)) if q + i > 0 => {
                                    log::info!("recovered: {q} requeued, {i} interrupted")
                                }
                                Ok(_) => {}
                                Err(e) => log::error!("recover failed: {e:#}"),
                            }
                        }
                        loop {
                            match studio.claim_next() {
                                Ok(Some(job)) => {
                                    let s = studio.clone();
                                    std::thread::spawn(move || {
                                        s.execute(&job);
                                        s.wake();
                                    });
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    log::error!("claim failed: {e:#}");
                                    break;
                                }
                            }
                        }
                    }
                    Ok(false) => holding = false,
                    Err(e) => log::error!("lease failed: {e:#}"),
                }
                // Heartbeat well inside the 15 s takeover window; new work wakes us early.
                let _ = studio.wake.1.recv_timeout(Duration::from_secs(2));
            }
        })
        .expect("spawn runner thread")
}
