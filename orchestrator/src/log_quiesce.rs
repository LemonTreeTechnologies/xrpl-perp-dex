//! Log-mode upgrade tooling: quiesce this node's batch producer.
//!
//! A state-preserving enclave upgrade (Path-A) exports each member's state at one cut. The cut is only
//! the same on every member if nobody produces while it is taken, so the operator quiesces the producer
//! of every member first, checks the cut (`log-cut-preflight`), and resumes afterwards.
//!
//! What quiesce does, and does not do:
//! - this node's producer begins no new batch while quiesced: no orders, no idle tick, no E1/E2/E4/E6,
//!   no held E8/E9 proposal is carried. Requests queued for the producer are answered at once with a
//!   refusal naming the quiesce (never left to time out);
//! - a batch never stays open because of it. The producer begins, fills and commits a batch inside one
//!   step of the node loop, and the quiesce flag is only read at the start of that step, so a quiesce
//!   issued mid-batch takes effect after that batch's commit, never in the middle of it;
//! - the follower keeps applying certified batches (from a member that is not quiesced), the rejoin,
//!   the certificate sweep and the state transfer keep running;
//! - the election is untouched: a quiesced leader stays the leader. Quiescing only the leader therefore
//!   stops production cluster-wide until it resumes; the upgrade quiesces all members.
//!
//! Lifetime: the flag lives in this process only. A restart comes up NOT quiesced, unless the operator
//! starts the orchestrator with `--log-start-quiesced` (for example to keep a freshly promoted node from
//! producing until its operator resumes it). Nothing about it is persisted: a crash or a restart during
//! an upgrade can only leave a node producing, never stuck silent with nobody knowing why.
//!
//! The control is served on the log admin listener (`--log-propose-listen`), the same operator-only
//! surface (unix socket at mode 0600, or loopback) as the E8/E9 proposal route: there is no other way in.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What the operator asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Quiesce,
    Resume,
}

/// What a request did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// the state changed
    Changed,
    /// the node was already in the asked state (idempotent: a retry is harmless)
    Already,
}

/// The transition, as a pure function of the current flag: (the new flag, what changed).
pub fn transition(quiesced: bool, op: Op) -> (bool, Outcome) {
    let want = op == Op::Quiesce;
    if quiesced == want {
        (quiesced, Outcome::Already)
    } else {
        (want, Outcome::Changed)
    }
}

/// Whether the producer may begin a batch this step.
pub fn producer_may_begin(quiesced: bool) -> bool {
    !quiesced
}

#[derive(Debug)]
struct State {
    quiesced: bool,
    /// when the current quiesce began (None while producing)
    since: Option<Instant>,
}

/// This node's quiesce flag, shared by the admin route (writes) and the node loop (reads).
#[derive(Debug)]
pub struct Quiesce(Mutex<State>);

impl Default for Quiesce {
    fn default() -> Self {
        Self::new(false)
    }
}

impl Quiesce {
    /// `start_quiesced` comes from `--log-start-quiesced` (default off).
    pub fn new(start_quiesced: bool) -> Self {
        Quiesce(Mutex::new(State {
            quiesced: start_quiesced,
            since: start_quiesced.then(Instant::now),
        }))
    }

    pub fn apply(&self, op: Op) -> Outcome {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (q, out) = transition(s.quiesced, op);
        if out == Outcome::Changed {
            s.quiesced = q;
            s.since = q.then(Instant::now);
        }
        out
    }

    pub fn is_quiesced(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).quiesced
    }

    /// How long this node has been quiesced (None while producing).
    pub fn quiesced_for(&self) -> Option<Duration> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .since
            .map(|t| t.elapsed())
    }
}

/// The refusal a request queued for a quiesced producer gets.
pub const REFUSAL: &str = "the replicated log is quiesced on this node (an operator paused batch \
                           production for maintenance); retry later";

/// `POST /v1/admin/log/quiesce` and `POST /v1/admin/log/resume`, answering `{quiesced, outcome}`.
/// Merged into the log admin listener's router, so it is reachable only where that listener is.
pub fn router(q: std::sync::Arc<Quiesce>) -> axum::Router {
    let route = |op: Op| {
        let q = q.clone();
        axum::routing::post(move || {
            let q = q.clone();
            async move {
                let outcome = q.apply(op);
                tracing::warn!(
                    ?op,
                    ?outcome,
                    "log admin: producer {}",
                    if q.is_quiesced() {
                        "QUIESCED (no new batches from this node)"
                    } else {
                        "resumed"
                    }
                );
                axum::Json(serde_json::json!({
                    "quiesced": q.is_quiesced(),
                    "outcome": outcome,
                }))
            }
        })
    };
    axum::Router::new()
        .route("/v1/admin/log/quiesce", route(Op::Quiesce))
        .route("/v1/admin/log/resume", route(Op::Resume))
}

/// `log-quiesce` / `log-resume`: one call to this node's log admin listener.
pub async fn cli(admin: &str, op: Op) -> anyhow::Result<()> {
    let path = match op {
        Op::Quiesce => "/v1/admin/log/quiesce",
        Op::Resume => "/v1/admin/log/resume",
    };
    let (code, body) = crate::admin_listen::admin_call(admin, "POST", path, None).await?;
    anyhow::ensure!(
        code == 200,
        "the log admin listener answered {code}: {body}"
    );
    println!("{body}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_transitions() {
        assert_eq!(transition(false, Op::Quiesce), (true, Outcome::Changed));
        assert_eq!(transition(true, Op::Quiesce), (true, Outcome::Already));
        assert_eq!(transition(true, Op::Resume), (false, Outcome::Changed));
        assert_eq!(transition(false, Op::Resume), (false, Outcome::Already));
    }

    #[test]
    fn the_producer_begins_only_when_not_quiesced() {
        assert!(producer_may_begin(false));
        assert!(!producer_may_begin(true));
    }

    #[test]
    fn a_new_process_is_not_quiesced_unless_configured() {
        let q = Quiesce::default();
        assert!(!q.is_quiesced());
        assert!(q.quiesced_for().is_none());
        let q = Quiesce::new(true);
        assert!(q.is_quiesced(), "--log-start-quiesced");
        assert!(q.quiesced_for().is_some());
    }

    #[test]
    fn quiesce_is_reversible_and_idempotent() {
        let q = Quiesce::default();
        assert_eq!(q.apply(Op::Quiesce), Outcome::Changed);
        assert!(q.is_quiesced() && q.quiesced_for().is_some());
        assert_eq!(q.apply(Op::Quiesce), Outcome::Already);
        assert_eq!(q.apply(Op::Resume), Outcome::Changed);
        assert!(!q.is_quiesced() && q.quiesced_for().is_none());
        assert_eq!(q.apply(Op::Resume), Outcome::Already);
    }

    /// The routes are served only through the admin listener (here its unix-socket form) and flip
    /// the flag the producer reads.
    #[tokio::test]
    async fn the_routes_flip_the_flag_through_the_admin_socket() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.path().join("log.sock");
        let q = std::sync::Arc::new(Quiesce::default());
        let (s2, app) = (sock.clone(), router(q.clone()));
        tokio::spawn(async move {
            let _ = crate::admin_listen::serve_admin(
                "log-propose-listen",
                s2.to_str().unwrap(),
                app,
                "log",
            )
            .await;
        });
        for _ in 0..200 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let s = sock.to_str().unwrap();
        let (c, b) = crate::admin_listen::admin_call(s, "POST", "/v1/admin/log/quiesce", None)
            .await
            .unwrap();
        assert_eq!(c, 200, "{b}");
        assert!(
            b.contains("\"quiesced\":true") && b.contains("changed"),
            "{b}"
        );
        assert!(q.is_quiesced());
        let (_, b) = crate::admin_listen::admin_call(s, "POST", "/v1/admin/log/quiesce", None)
            .await
            .unwrap();
        assert!(b.contains("already"), "{b}");
        let (c, _) = crate::admin_listen::admin_call(s, "POST", "/v1/admin/log/resume", None)
            .await
            .unwrap();
        assert_eq!(c, 200);
        assert!(!q.is_quiesced());
    }
}
