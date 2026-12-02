//! Process-wide cloud enhancement dispatcher (ADR-0019).
//!
//! One std thread, **no tokio, no network, no credentials**. It receives every
//! session's [`CloudJob`] over a single mpsc and forwards to [`super::cloud_mux`]
//! (never executed on this thread). Local 4M runs on the sync filter path only.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};

use auri_capabilities::set_idle_priority;
use kernel::protocol::stage::CloudJob;

use super::cloud_mux;

/// Shared sender into the process-wide dispatcher thread (spawned on first use).
///
/// If the thread cannot be spawned the receiver is dropped: sends fail silently in
/// the Scheduler and enhancement degrades to "none" — never a panic on the key path.
pub fn shared_sender() -> Sender<CloudJob> {
    static TX: OnceLock<Mutex<Sender<CloudJob>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = channel::<CloudJob>();
        if let Err(e) = std::thread::Builder::new()
            .name("auri-cloud-dispatch".into())
            .spawn(move || run(rx))
        {
            tracing::error!("auri cloud dispatcher spawn failed: {e}");
        }
        Mutex::new(tx)
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .clone()
}

fn run(rx: Receiver<CloudJob>) {
    set_idle_priority();
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        while let Ok(next) = rx.try_recv() {
            batch.push(next);
        }
        for job in batch {
            cloud_mux::submit(job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_sender_is_one_process_wide_channel_and_survives_clones() {
        let a = shared_sender();
        let b = shared_sender();
        for tx in [a, b] {
            tx.send(CloudJob {
                session_id: kernel::protocol::epoch::SessionId(u64::MAX),
                generation: 0,
                ticket: 0,
                cancel_flag: Default::default(),
                endpoint: Default::default(),
                sentence_post: None,
                payload: kernel::protocol::stage::CloudPayload::CancelInFlight,
            })
            .unwrap();
        }
    }
}
