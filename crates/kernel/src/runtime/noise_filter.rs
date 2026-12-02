//! P4-A NoiseFilter gate: decision/execution/resource budgets.
//!
//! The gate is intentionally synchronous and non-blocking. A run that cannot
//! fit the decision budget is skipped immediately; in-flight concurrency is
//! bounded; results whose generation/deadline no longer match are rejected.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoiseFilterBudget {
    /// Maximum time allowed to decide whether to dispatch.
    pub decision_us: u64,
    /// Maximum execution wall-clock time for one run.
    pub execution_us: u64,
    /// Maximum candidate positions in one run.
    pub max_candidates: usize,
    /// Maximum concurrent runs.
    pub max_concurrency: usize,
}

impl Default for NoiseFilterBudget {
    fn default() -> Self {
        Self {
            decision_us: 2_000,
            execution_us: 20_000,
            max_candidates: 64,
            max_concurrency: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoiseFilterSkip {
    DecisionDeadline,
    TooManyCandidates,
    ConcurrencyLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoiseTicket {
    pub seq: u64,
    /// Monotonic deadline in microseconds.
    pub deadline_us: u64,
    pub generation: u64,
}

/// RAII guard for one in-flight noise run. Dropping it releases the
/// concurrency slot even on early returns.
pub struct NoiseFilterPermit<'a> {
    gate: &'a NoiseFilterGate,
    pub ticket: NoiseTicket,
}

impl Drop for NoiseFilterPermit<'_> {
    fn drop(&mut self) {
        self.gate.finish();
    }
}

#[derive(Debug)]
pub struct NoiseFilterGate {
    in_flight: AtomicUsize,
    next_seq: AtomicU64,
    generation: AtomicU64,
    budget: NoiseFilterBudget,
}

impl NoiseFilterGate {
    pub fn new(budget: NoiseFilterBudget) -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
            next_seq: AtomicU64::new(1),
            generation: AtomicU64::new(0),
            budget,
        }
    }

    pub fn budget(&self) -> NoiseFilterBudget {
        self.budget
    }

    pub fn new_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Decision budget is checked before acquiring a concurrency slot. The
    /// caller supplies its plan estimate; no blocking or waiting is allowed.
    pub fn begin(
        &self,
        planned_candidates: usize,
        estimated_us: u64,
        now_us: u64,
    ) -> Result<NoiseTicket, NoiseFilterSkip> {
        self.begin_with_budget(
            planned_candidates,
            estimated_us,
            now_us,
            self.budget.decision_us,
            self.budget.execution_us,
            self.budget.max_candidates,
        )
    }

    /// Per-call budget while keeping one shared concurrency gate.
    pub fn begin_with_budget(
        &self,
        planned_candidates: usize,
        estimated_us: u64,
        now_us: u64,
        decision_us: u64,
        execution_us: u64,
        max_candidates: usize,
    ) -> Result<NoiseTicket, NoiseFilterSkip> {
        if planned_candidates > max_candidates {
            return Err(NoiseFilterSkip::TooManyCandidates);
        }
        if estimated_us > decision_us {
            return Err(NoiseFilterSkip::DecisionDeadline);
        }
        let mut current = self.in_flight.load(Ordering::Acquire);
        loop {
            if current >= self.budget.max_concurrency.max(1) {
                return Err(NoiseFilterSkip::ConcurrencyLimit);
            }
            match self.in_flight.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        Ok(NoiseTicket {
            seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
            deadline_us: now_us.saturating_add(execution_us),
            generation: self.generation(),
        })
    }

    pub fn begin_permit_with_budget(
        &self,
        planned_candidates: usize,
        estimated_us: u64,
        now_us: u64,
        decision_us: u64,
        execution_us: u64,
        max_candidates: usize,
    ) -> Result<NoiseFilterPermit<'_>, NoiseFilterSkip> {
        let ticket = self.begin_with_budget(
            planned_candidates,
            estimated_us,
            now_us,
            decision_us,
            execution_us,
            max_candidates,
        )?;
        Ok(NoiseFilterPermit { gate: self, ticket })
    }

    /// Returns whether a result is still applicable. Stale generation or an
    /// expired execution deadline is dropped; the concurrency slot is released
    /// by `finish` regardless.
    pub fn accept(&self, ticket: NoiseTicket, current_generation: u64, now_us: u64) -> bool {
        ticket.generation == current_generation && now_us <= ticket.deadline_us
    }

    pub fn finish(&self) {
        let _ = self
            .in_flight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some(value.saturating_sub(1))
            });
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NoiseFilterJob {
    pub ticket: NoiseTicket,
    pub input: String,
    pub planned_candidates: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NoiseFilterResult {
    pub ticket: NoiseTicket,
    pub input: String,
    pub scores: Vec<(String, f32)>,
}

/// P4-A3 async worker boundary. The executor owns model invocation; this
/// worker only enforces shared-gate admission, deadline expiry, and stale
/// result rejection. It never blocks a caller.
#[derive(Clone)]
pub struct NoiseFilterWorker {
    gate: Arc<NoiseFilterGate>,
    pending: Arc<Mutex<VecDeque<NoiseFilterJob>>>,
    completed: Arc<Mutex<Vec<NoiseFilterResult>>>,
}

impl NoiseFilterWorker {
    pub fn new(budget: NoiseFilterBudget) -> Self {
        Self {
            gate: Arc::new(NoiseFilterGate::new(budget)),
            pending: Arc::new(Mutex::new(VecDeque::new())),
            completed: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn gate(&self) -> &NoiseFilterGate {
        &self.gate
    }

    pub fn submit(
        &self,
        input: String,
        planned_candidates: usize,
        estimated_us: u64,
        now_us: u64,
    ) -> Result<NoiseTicket, NoiseFilterSkip> {
        let ticket = self.gate.begin(planned_candidates, estimated_us, now_us)?;
        self.pending.lock().unwrap().push_back(NoiseFilterJob {
            ticket,
            input,
            planned_candidates,
        });
        Ok(ticket)
    }

    /// Pull one job. The executor must eventually call `complete` or `expire`;
    /// dropping a job without either leaks its gate slot.
    pub fn next_job(&self) -> Option<NoiseFilterJob> {
        self.pending.lock().unwrap().pop_front()
    }

    pub fn expire(&self, now_us: u64, current_generation: u64) -> usize {
        let mut pending = self.pending.lock().unwrap();
        let before = pending.len();
        pending.retain(|job| {
            let alive =
                job.ticket.generation == current_generation && now_us <= job.ticket.deadline_us;
            if !alive {
                self.gate.finish();
            }
            alive
        });
        before - pending.len()
    }

    pub fn complete_ticket(
        &self,
        ticket: NoiseTicket,
        input: &str,
        scores: Vec<(String, f32)>,
        now_us: u64,
        current_generation: u64,
    ) -> Option<NoiseFilterResult> {
        self.complete(
            NoiseFilterJob {
                ticket,
                input: input.to_string(),
                planned_candidates: 0,
            },
            scores,
            now_us,
            current_generation,
        )
    }

    pub fn complete(
        &self,
        job: NoiseFilterJob,
        scores: Vec<(String, f32)>,
        now_us: u64,
        current_generation: u64,
    ) -> Option<NoiseFilterResult> {
        let applicable = self.gate.accept(job.ticket, current_generation, now_us);
        self.gate.finish();
        if !applicable {
            return None;
        }
        let result = NoiseFilterResult {
            ticket: job.ticket,
            input: job.input,
            scores,
        };
        self.completed.lock().unwrap().push(result.clone());
        Some(result)
    }

    pub fn take_results(&self) -> Vec<NoiseFilterResult> {
        std::mem::take(&mut *self.completed.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_budget_skips_without_blocking() {
        let gate = NoiseFilterGate::new(NoiseFilterBudget::default());
        assert_eq!(
            gate.begin(4, 2_001, 0),
            Err(NoiseFilterSkip::DecisionDeadline)
        );
        assert_eq!(gate.in_flight(), 0);
    }

    #[test]
    fn candidate_and_concurrency_limits_are_hard() {
        let budget = NoiseFilterBudget {
            max_candidates: 2,
            max_concurrency: 1,
            ..NoiseFilterBudget::default()
        };
        let gate = NoiseFilterGate::new(budget);
        assert_eq!(gate.begin(3, 0, 0), Err(NoiseFilterSkip::TooManyCandidates));
        let ticket = gate.begin(2, 0, 0).unwrap();
        assert_eq!(gate.begin(1, 0, 0), Err(NoiseFilterSkip::ConcurrencyLimit));
        gate.finish();
        let _ = ticket;
        assert_eq!(gate.in_flight(), 0);
    }

    #[test]
    fn stale_or_expired_results_are_dropped() {
        let gate = NoiseFilterGate::new(NoiseFilterBudget {
            execution_us: 10,
            ..NoiseFilterBudget::default()
        });
        let generation = gate.new_generation();
        let ticket = gate.begin(1, 0, 0).unwrap();
        assert!(gate.accept(ticket, generation, 10));
        assert!(!gate.accept(ticket, generation, 11));
        gate.finish();
        gate.new_generation();
        let ticket = gate.begin(1, 0, 20).unwrap();
        assert!(!gate.accept(ticket, generation, 20));
        gate.finish();
    }
    #[test]
    fn worker_limits_concurrency_and_releases_on_completion() {
        let worker = NoiseFilterWorker::new(NoiseFilterBudget {
            max_concurrency: 1,
            ..NoiseFilterBudget::default()
        });
        let first = worker.submit("a".into(), 1, 0, 0).unwrap();
        assert_eq!(
            worker.submit("b".into(), 1, 0, 0),
            Err(NoiseFilterSkip::ConcurrencyLimit)
        );
        let job = worker.next_job().unwrap();
        assert!(worker
            .complete(job, vec![("a".into(), 1.0)], 0, worker.gate().generation())
            .is_some());
        assert_eq!(worker.take_results().len(), 1);
        let _ = first;
        assert_eq!(worker.gate().in_flight(), 0);
    }

    #[test]
    fn worker_drops_stale_results_and_expires_jobs() {
        let worker = NoiseFilterWorker::new(NoiseFilterBudget {
            execution_us: 5,
            ..NoiseFilterBudget::default()
        });
        let generation = worker.gate().new_generation();
        let _ = worker.submit("stale".into(), 1, 0, 0).unwrap();
        let job = worker.next_job().unwrap();
        assert!(worker
            .complete(job, vec![("x".into(), 1.0)], 0, generation + 1)
            .is_none());
        assert_eq!(worker.gate().in_flight(), 0);

        let _ = worker.submit("expired".into(), 1, 0, 0).unwrap();
        assert_eq!(worker.expire(6, generation + 1), 1);
        assert_eq!(worker.gate().in_flight(), 0);
    }
}
