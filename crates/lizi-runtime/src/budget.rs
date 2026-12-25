//! One account for a turn tree. A reservation is a scheduling allowance,
//! not a provider-side spending cap. In-flight calls can still incur a final charge.
use std::sync::{Arc, Mutex};

#[derive(Debug, Default)]
struct Ledger {
    limit: f64,
    spent: f64,
    held: f64,
    started: bool,
}

#[derive(Debug)]
struct Allowance {
    ledger: Arc<Mutex<Ledger>>,
    remaining: Mutex<f64>,
    parent: Option<Arc<Allowance>>,
}

impl Drop for Allowance {
    fn drop(&mut self) {
        if let (Ok(mut ledger), Ok(remaining)) = (self.ledger.lock(), self.remaining.lock()) {
            if let Some(parent) = &self.parent {
                if let Ok(mut parent_remaining) = parent.remaining.lock() {
                    *parent_remaining += *remaining;
                }
            } else {
                ledger.held = (ledger.held - *remaining).max(0.0);
            }
        }
    }
}

#[derive(Clone, Default, Debug)]
pub(super) struct SharedBudget {
    ledger: Arc<Mutex<Ledger>>,
    child: Option<Arc<Allowance>>,
}

impl SharedBudget {
    pub fn start(&self, limit: f64, spent: f64) {
        let mut ledger = self.ledger.lock().unwrap();
        if self.child.is_none() {
            *ledger = Ledger {
                limit,
                spent,
                held: 0.0,
                started: true,
            };
        }
    }

    /// Divide the as-yet unallocated balance before polling a batch. Dropping
    /// an aborted/unused child returns its unspent allowance.
    pub fn reserve(&self, remaining_workers: usize) -> Self {
        let mut ledger = self.ledger.lock().unwrap();
        if !ledger.started {
            return self.clone();
        }
        let denominator = remaining_workers.max(1) as f64;
        let amount = if let Some(parent) = &self.child {
            // A nested worker divides its immediate parent's allowance. It
            // cannot reserve a second share of the root's unassigned balance.
            let mut remaining = parent.remaining.lock().unwrap();
            let amount = *remaining / denominator;
            *remaining -= amount;
            amount
        } else {
            let amount = (ledger.limit - ledger.spent - ledger.held).max(0.0) / denominator;
            ledger.held += amount;
            amount
        };
        Self {
            ledger: self.ledger.clone(),
            child: Some(Arc::new(Allowance {
                ledger: self.ledger.clone(),
                remaining: Mutex::new(amount),
                parent: self.child.clone(),
            })),
        }
    }

    pub fn charge(&self, cost: f64) {
        let mut ledger = self.ledger.lock().unwrap();
        let cost = if cost.is_finite() {
            cost.max(0.0)
        } else {
            f64::INFINITY
        };
        ledger.spent += cost;
        if let Some(child) = &self.child {
            let mut remaining = child.remaining.lock().unwrap();
            let used = cost.min(*remaining);
            *remaining -= used;
            ledger.held = (ledger.held - used).max(0.0);
        }
    }

    pub fn exhausted(&self) -> bool {
        let ledger = self.ledger.lock().unwrap();
        if !ledger.started {
            return false;
        }
        if ledger.spent >= ledger.limit {
            return true;
        }
        match &self.child {
            Some(child) => *child.remaining.lock().unwrap() <= 0.0,
            None => ledger.limit - ledger.spent - ledger.held <= 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn children_hold_a_share_and_release_unused_credit() {
        let parent = SharedBudget::default();
        parent.start(1.0, 0.25);
        let a = parent.reserve(2);
        let b = parent.reserve(1);
        assert!(parent.exhausted());
        a.charge(0.375);
        assert!(a.exhausted());
        assert!(!b.exhausted());
        b.charge(0.125);
        drop(b);
        assert!(!parent.exhausted());
        parent.charge(0.25);
        assert!(parent.exhausted());
        assert_eq!(parent.ledger.lock().unwrap().spent, 1.0);
    }

    #[test]
    fn overrun_of_one_worker_stops_other_workers() {
        let parent = SharedBudget::default();
        parent.start(0.1, 0.0);
        let a = parent.reserve(2);
        let b = parent.reserve(1);
        a.charge(0.12);
        assert!(parent.exhausted() && b.exhausted());
    }

    #[test]
    fn grandchild_draws_and_returns_credit_to_immediate_parent() {
        let root = SharedBudget::default();
        root.start(1.0, 0.0);
        let parent = root.reserve(2); // 0.5 remains for root integration.
        let grandchild = parent.reserve(2);
        grandchild.charge(0.1);
        drop(grandchild);
        parent.charge(0.4);
        assert!(parent.exhausted());
        drop(parent);
        root.charge(0.5);
        assert!(root.exhausted());
    }
}
