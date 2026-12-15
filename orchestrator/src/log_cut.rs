//! Log-mode upgrade tooling: the consistent-cut preflight and the allowlist read-back.
//!
//! A Path-A upgrade exports every member's state; the members must export the SAME state, or the new
//! enclaves come up at different heads (a node behind an uncertified batch cannot catch up across the
//! upgrade). `log-cut-preflight` reads each member's `/v1/system/status` (`log` section) and passes only
//! when every condition below holds on every member, and names each one that does not:
//! - the node runs the replicated log and is not halted, diverged or fenced;
//! - its producer is quiesced, and the cut read was taken while it was (and is fresh);
//! - no batch builder is open;
//! - the head batch is stored AND certified on that node (stored seq == final seq == enclave seq);
//! - it holds no E8/E9 proposal (nothing would be carried into the first batch after the upgrade);
//! - its withdrawal sweep ran recently, and every reserved withdrawal it found landed on the ledger
//!   but not settled yet, or stranded, is one the NEW side can settle after the cut. The upgrade does
//!   not carry the host's buffered validations, so a row may cross only when both hold:
//!   (a) it is provable HISTORICALLY from on-chain data: the tx at its Sequence is in a validated
//!   ledger, it is the row's own Payment, and this node built the historical (XHWF) proof for it
//!   during the last sweep while quiesced (the ledger and its links were fetched, the proof node
//!   answered, a recent ledger with a full quorum anchors it); a tes row crosses as kind 2, a tec
//!   row as kind 6. A stranded row (no Payment landed) or a different tx at S never crosses;
//!   (b) the enclave staged in this node's free slot (the NEW that will be promoted) was read
//!   recently, is not this node's own enclave, and, for a kind-6 row, advertises
//!   `capabilities.wd_settle_kind6` (kind 2 needs no capability bit: every enclave since the
//!   first replicated-log withdrawal settle has it). An unreadable NEW blocks.
//!   Each member reports this split itself (`withdrawals.crossable` / `withdrawals.blocked` /
//!   `staged`); the preflight re-checks the staged read, and passes only when EVERY member reports
//!   the same crossable rows and the same staged MRENCLAVE. Any blocked row, any disagreement, or a
//!   member that does not report the split (an older orchestrator) refuses, as before;
//! - it is not amnesic: its orchestrator's own probe saw the enclave answer "not amnesic" (rejoined
//!   since it started), recently. A missing, unreadable or stale amnesia state fails;
//! - and across the members: the same seq, the same chain hash and the same view digest.
//!
//! `log-allowlist-check` reads the same status and passes when every member reports the same
//! allowlist head (epoch and digest), optionally at an expected epoch: the E9 admitted the new
//! measurement on all of them.
//!
//! These are reads of what each orchestrator reports from its own enclave. The members' enclaves remain
//! the authority (the view digest is the enclave's, recomputed at load after the import).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CutJson {
    pub seq: u64,
    pub chain_hash: String,
    pub view_digest: String,
    pub builder_open: bool,
    pub fenced: bool,
    pub read_while_quiesced: bool,
    pub age_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct WithdrawalsJson {
    pub rows: u64,
    pub landed_unsettled: u64,
    pub stranded: u64,
    pub age_ms: u64,
    /// The landed rows the NEW side can settle after the cut (see the module doc). Absent: an
    /// orchestrator that does not report the split; its landed/stranded rows refuse the cut.
    pub crossable: Option<Vec<CrossRow>>,
    /// The landed/stranded rows that may not cross, each with why.
    pub blocked: Option<Vec<BlockedRow>>,
    /// `crossable`'s length, for an operator reading the status.
    pub crossable_historical: Option<u64>,
}

/// A landed withdrawal row the NEW side settles after the cut from on-chain data: `kind` is the
/// historical settle kind it takes (2 for tes, 6 for tec).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CrossRow {
    pub sequence: u32,
    pub kind: u8,
}

/// A landed or stranded withdrawal row that may not cross the cut, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedRow {
    pub sequence: u32,
    pub reason: String,
}

/// This node's read of the enclave staged in its free slot (the NEW of the upgrade) and of its own.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StagedJson {
    /// The free slot's API base this node reads.
    pub base: String,
    /// The staged enclave's MRENCLAVE (hex), when its `/version` was read.
    pub mrenclave: Option<String>,
    /// This node's own enclave's MRENCLAVE (hex), read with it.
    pub own_mrenclave: Option<String>,
    pub wd_settle_kind6: bool,
    /// The last read failed (the slot is empty or not answering).
    pub error: Option<String>,
    pub age_ms: u64,
    #[serde(skip)]
    pub at: Option<std::time::Instant>,
}

/// The two enclave slots of a node (`perp/` and `perp-next/`, crate::node_deploy): the live one
/// and the free one, where an upgrade stages NEW. Which port is live depends on the layout.
pub const SLOT_PORTS: [u16; 2] = [9088, 9089];

/// The free slot's API base, derived from this node's own enclave base: the same scheme, host and
/// path on the OTHER slot port. `None` when the own port is not one of [`SLOT_PORTS`] (no free slot
/// is known: crossing rows then block). An explicit `--log-staged-enclave-url` takes precedence.
pub fn staged_base(own: &str) -> Option<String> {
    let mut u = reqwest::Url::parse(own).ok()?;
    let other = match u.port()? {
        p if p == SLOT_PORTS[0] => SLOT_PORTS[1],
        p if p == SLOT_PORTS[1] => SLOT_PORTS[0],
        _ => return None,
    };
    u.set_port(Some(other)).ok()?;
    Some(u.as_str().trim_end_matches('/').to_string())
}

/// How old the staged-enclave read may be (it repeats every 10 s).
pub const MAX_STAGED_AGE_MS: u64 = 60_000;

/// Why the staged NEW cannot settle a crossing row (`need_kind6` for a kind-6 row), or `None`.
/// Fail-closed: no read, a failed read, a stale read, a missing MRENCLAVE, or the free slot
/// answering with this node's own enclave each block.
pub fn staged_failure(st: Option<&StagedJson>, need_kind6: bool) -> Option<String> {
    let Some(st) = st else {
        return Some("no staged-enclave read (this node knows no free slot)".into());
    };
    if let Some(e) = &st.error {
        return Some(format!(
            "the staged enclave at {} is unreadable: {e}",
            st.base
        ));
    }
    if st.age_ms > MAX_STAGED_AGE_MS {
        return Some(format!(
            "the staged-enclave read is {} ms old (max {MAX_STAGED_AGE_MS})",
            st.age_ms
        ));
    }
    let (Some(new), Some(own)) = (st.mrenclave.as_deref(), st.own_mrenclave.as_deref()) else {
        return Some("the staged or own MRENCLAVE is unknown".into());
    };
    if new.is_empty() || new.eq_ignore_ascii_case(own) {
        return Some(format!(
            "the free slot {} answers with this node's own enclave: no NEW is staged there",
            st.base
        ));
    }
    if need_kind6 && !st.wd_settle_kind6 {
        return Some(format!(
            "the staged NEW {new} does not advertise capabilities.wd_settle_kind6"
        ));
    }
    None
}

/// Member side: split the sweep's historically provable rows by what the staged NEW can settle.
/// `kind6_flag` is this orchestrator's `--log-wd-kind5` (kind 6 is proposed only with it on).
/// Rows the sweep could not prove come in `not_provable` and stay blocked.
pub fn member_split(
    provable: &[CrossRow],
    not_provable: &[BlockedRow],
    staged: Option<&StagedJson>,
    kind6_flag: bool,
) -> (Vec<CrossRow>, Vec<BlockedRow>) {
    let mut cross = Vec::new();
    let mut blocked = not_provable.to_vec();
    for r in provable {
        let why = match r.kind {
            crate::log_entry::WD_FINALIZE_HISTORICAL => staged_failure(staged, false),
            crate::log_entry::WD_ROLLBACK_FAILED_HISTORICAL if !kind6_flag => {
                Some("kind 6 needs --log-wd-kind5 on this orchestrator, which is off".into())
            }
            crate::log_entry::WD_ROLLBACK_FAILED_HISTORICAL => staged_failure(staged, true),
            k => Some(format!("kind {k} has no historical form")),
        };
        match why {
            None => cross.push(r.clone()),
            Some(reason) => blocked.push(BlockedRow {
                sequence: r.sequence,
                reason,
            }),
        }
    }
    cross.sort();
    blocked.sort_by_key(|b| b.sequence);
    (cross, blocked)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AllowJson {
    pub epoch: u64,
    pub digest: String,
    pub age_ms: u64,
}

/// The fields of the status `log` section the checks read. Absent fields take their defaults, so an
/// orchestrator that predates this tooling reads as "not quiesced, no cut", and fails, never passes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MemberLog {
    pub mode: String,
    pub on: bool,
    pub enclave_seq: u64,
    pub stored_seq: Option<u64>,
    pub final_seq: Option<u64>,
    pub halted: Option<i64>,
    pub diverged: bool,
    pub quiesced: bool,
    pub proposals_held: usize,
    pub cut: Option<CutJson>,
    pub allowlist: Option<AllowJson>,
    /// The last complete withdrawal sweep. Absent (an orchestrator without it, or before its first
    /// sweep) fails the preflight.
    pub withdrawals: Option<WithdrawalsJson>,
    /// Read as raw JSON so that a missing or garbage value is a named failure of this member (it
    /// counts as amnesic), never a parse error of the whole section and never a default `false`.
    pub amnesic: Option<serde_json::Value>,
    pub amnesic_age_ms: Option<serde_json::Value>,
    /// This node's read of the enclave staged in its free slot (see [`StagedJson`]).
    pub staged: Option<StagedJson>,
}

/// The amnesia condition on one member: `None` when it reports `amnesic: false` from a probe no
/// older than `max_age_ms`, else why it counts as amnesic. Fail-closed: only an explicit JSON
/// `false` with a readable, fresh age passes.
pub fn amnesia_failure(n: &str, m: &MemberLog, max_age_ms: u64) -> Option<String> {
    match m.amnesic.as_ref() {
        None => {
            return Some(format!(
                "{n}: reports no amnesia state (an orchestrator without it): counted as amnesic"
            ))
        }
        Some(serde_json::Value::Bool(false)) => {}
        Some(serde_json::Value::Bool(true)) => {
            return Some(format!(
                "{n}: amnesic (its enclave has not rejoined since it started): wait for the rejoin"
            ))
        }
        Some(v) => {
            return Some(format!(
                "{n}: its amnesia state is unreadable ({v}): counted as amnesic"
            ))
        }
    }
    match m
        .amnesic_age_ms
        .as_ref()
        .and_then(serde_json::Value::as_u64)
    {
        Some(a) if a <= max_age_ms => None,
        Some(a) => Some(format!(
            "{n}: its amnesia state is {a} ms old (max {max_age_ms}): counted as amnesic"
        )),
        None => Some(format!(
            "{n}: the age of its amnesia state is missing or unreadable ({:?}): counted as amnesic",
            m.amnesic_age_ms
        )),
    }
}

/// A cut read older than this is not trusted (it refreshes every few seconds while quiesced).
pub const MAX_CUT_AGE_MS: u64 = 15_000;

/// How old the last complete withdrawal sweep may be (the sweep runs every 10 s by default, and each
/// pass reads the ledger).
pub const MAX_WITHDRAWAL_SWEEP_AGE_MS: u64 = 60_000;

/// The withdrawal condition on one member: `None` when its last complete sweep is fresh and every
/// landed-but-unsettled or stranded row it found is crossable (module doc), else why not.
/// Fail-closed on an absent sweep, on a member that does not report the split, and on any blocked row.
/// The cross-member agreement is [`crossing_disagreement`].
pub fn withdrawals_failure(n: &str, m: &MemberLog) -> Option<String> {
    let Some(w) = m.withdrawals.as_ref() else {
        return Some(format!(
            "{n}: reports no withdrawal sweep (an orchestrator without it, or its first sweep has not completed)"
        ));
    };
    if w.age_ms > MAX_WITHDRAWAL_SWEEP_AGE_MS {
        return Some(format!(
            "{n}: its last complete withdrawal sweep is {} ms old (max {MAX_WITHDRAWAL_SWEEP_AGE_MS}): the ledger may be unreadable",
            w.age_ms
        ));
    }
    let stuck = w.landed_unsettled.saturating_add(w.stranded);
    if stuck == 0 {
        return None;
    }
    let head = format!(
        "{n}: {} withdrawal(s) landed on the ledger but not settled, {} stranded",
        w.landed_unsettled, w.stranded
    );
    let Some(cross) = w.crossable.as_ref() else {
        return Some(format!(
            "{head}, and it reports no crossing split (an orchestrator without it): resume, let them settle (a tec result settles by kind 5), then quiesce again"
        ));
    };
    let blocked = w.blocked.as_deref().unwrap_or_default();
    if !blocked.is_empty() {
        let why: Vec<String> = blocked
            .iter()
            .map(|b| format!("seq {}: {}", b.sequence, b.reason))
            .collect();
        return Some(format!(
            "{head}; {} crossable historically, {} not: {}. Resume and let them settle, or make them crossable, then quiesce again",
            cross.len(),
            blocked.len(),
            why.join("; ")
        ));
    }
    let mut seqs: Vec<u32> = cross.iter().map(|c| c.sequence).collect();
    seqs.sort_unstable();
    seqs.dedup();
    if seqs.len() != cross.len() || u64::try_from(cross.len()).ok() != Some(stuck) {
        return Some(format!(
            "{head}, but it reports {} crossable row(s) (distinct {}): the split does not cover them",
            cross.len(),
            seqs.len()
        ));
    }
    if let Some(c) = cross.iter().find(|c| {
        c.kind != crate::log_entry::WD_FINALIZE_HISTORICAL
            && c.kind != crate::log_entry::WD_ROLLBACK_FAILED_HISTORICAL
    }) {
        return Some(format!(
            "{head}: seq {} is reported crossable as kind {}, which has no historical form",
            c.sequence, c.kind
        ));
    }
    let need6 = cross
        .iter()
        .any(|c| c.kind == crate::log_entry::WD_ROLLBACK_FAILED_HISTORICAL);
    if let Some(why) = staged_failure(m.staged.as_ref(), need6) {
        return Some(format!("{head}, crossable historically, but {why}"));
    }
    None
}

/// Across the members: when any member has a landed or stranded row, every member must report the
/// same crossable rows and the same staged NEW MRENCLAVE. Any difference or missing field blocks
/// (the stricter reading wins).
pub fn crossing_disagreement(members: &[(String, MemberLog)]) -> Option<String> {
    let stuck = |m: &MemberLog| {
        m.withdrawals
            .as_ref()
            .is_some_and(|w| w.landed_unsettled > 0 || w.stranded > 0)
    };
    if !members.iter().any(|(_, m)| stuck(m)) {
        return None;
    }
    let view = |m: &MemberLog| {
        let rows = m.withdrawals.as_ref().and_then(|w| {
            w.crossable.as_ref().map(|c| {
                let mut c = c.clone();
                c.sort();
                c
            })
        });
        let new = m.staged.as_ref().and_then(|s| s.mrenclave.clone());
        (rows, new)
    };
    let v0 = view(&members[0].1);
    if v0.0.is_some() && v0.1.is_some() && members.iter().all(|(_, m)| view(m) == v0) {
        return None;
    }
    let all: Vec<String> = members
        .iter()
        .map(|(n, m)| {
            let (rows, new) = view(m);
            let rows = rows.map_or("none reported".to_string(), |r| {
                r.iter()
                    .map(|c| format!("{}:kind {}", c.sequence, c.kind))
                    .collect::<Vec<_>>()
                    .join(",")
            });
            format!("{n}=[{rows}] NEW {}", new.as_deref().unwrap_or("unknown"))
        })
        .collect();
    Some(format!(
        "the members disagree on the withdrawals crossing the cut or on the staged NEW: {}",
        all.join("; ")
    ))
}

/// The allowlist head is read every 30 s while the node is not quiesced.
pub const MAX_ALLOWLIST_AGE_MS: u64 = 60_000;

/// The cut every member agrees on, when the preflight passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    pub seq: u64,
    pub chain_hash: String,
    pub view_digest: String,
}

/// The preflight's verdict over (name, status) per member: the agreed cut, or every failed condition.
pub fn cut_verdict(
    members: &[(String, MemberLog)],
    max_age_ms: u64,
) -> std::result::Result<Cut, Vec<String>> {
    let mut f = Vec::new();
    if members.len() < 2 {
        f.push(format!(
            "only {} member(s) given: pass every member of the cluster",
            members.len()
        ));
    }
    {
        let mut names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        if names.len() != members.len() {
            f.push("the same member is given twice".into());
        }
    }
    for (n, m) in members {
        if m.mode != "follow" || !m.on {
            f.push(format!(
                "{n}: not running the replicated log (mode {:?}, on {})",
                m.mode, m.on
            ));
        }
        if let Some(c) = m.halted {
            f.push(format!("{n}: halted (code {c})"));
        }
        if m.diverged {
            f.push(format!("{n}: diverged from the log"));
        }
        if !m.quiesced {
            f.push(format!(
                "{n}: not quiesced (POST /v1/admin/log/quiesce on its log admin listener)"
            ));
        }
        f.extend(amnesia_failure(n, m, max_age_ms));
        f.extend(withdrawals_failure(n, m));
        if m.proposals_held > 0 {
            f.push(format!(
                "{n}: holds {} E8/E9 proposal(s); let the leader carry them (or let them expire) first",
                m.proposals_held
            ));
        }
        let Some(c) = m.cut.as_ref() else {
            f.push(format!(
                "{n}: no cut read yet (wait a few seconds after the quiesce)"
            ));
            continue;
        };
        if !c.read_while_quiesced {
            f.push(format!(
                "{n}: the cut read predates the quiesce (wait a few seconds)"
            ));
        }
        if c.age_ms > max_age_ms {
            f.push(format!(
                "{n}: the cut read is {} ms old (max {max_age_ms})",
                c.age_ms
            ));
        }
        if c.builder_open {
            f.push(format!("{n}: a batch builder is open in the enclave"));
        }
        if c.fenced {
            f.push(format!("{n}: the enclave is fenced"));
        }
        if m.enclave_seq != c.seq {
            f.push(format!(
                "{n}: the enclave head moved (seq {} now, {} at the cut read)",
                m.enclave_seq, c.seq
            ));
        }
        if m.stored_seq != Some(c.seq) {
            f.push(format!(
                "{n}: the store's last batch is {:?}, the enclave head is {}",
                m.stored_seq, c.seq
            ));
        }
        if m.final_seq != Some(c.seq) {
            f.push(format!(
                "{n}: the head batch {} has no stored certificate (final seq {:?})",
                c.seq, m.final_seq
            ));
        }
    }
    f.extend(crossing_disagreement(members));
    let cuts: Vec<(&str, &CutJson)> = members
        .iter()
        .filter_map(|(n, m)| m.cut.as_ref().map(|c| (n.as_str(), c)))
        .collect();
    if let Some((_, first)) = cuts.first() {
        let differ = |field: &str, get: &dyn Fn(&CutJson) -> String| {
            let v0 = get(first);
            if cuts.iter().any(|(_, c)| get(c) != v0) {
                let all: Vec<String> = cuts
                    .iter()
                    .map(|(n, c)| format!("{n}={}", get(c)))
                    .collect();
                Some(format!(
                    "the members disagree on the {field}: {}",
                    all.join(", ")
                ))
            } else {
                None
            }
        };
        f.extend(differ("seq", &|c| c.seq.to_string()));
        f.extend(differ("chain hash", &|c| c.chain_hash.clone()));
        f.extend(differ("view digest", &|c| c.view_digest.clone()));
        if f.is_empty() {
            return Ok(Cut {
                seq: first.seq,
                chain_hash: first.chain_hash.clone(),
                view_digest: first.view_digest.clone(),
            });
        }
    }
    Err(f)
}

/// The allowlist read-back: every member reports the same head, at `expect_epoch` when given.
pub fn allowlist_verdict(
    members: &[(String, MemberLog)],
    expect_epoch: Option<u64>,
    max_age_ms: u64,
) -> std::result::Result<(u64, String), Vec<String>> {
    let mut f = Vec::new();
    if members.len() < 2 {
        f.push(format!(
            "only {} member(s) given: pass every member of the cluster",
            members.len()
        ));
    }
    let mut heads = Vec::new();
    for (n, m) in members {
        match m.allowlist.as_ref() {
            None => f.push(format!("{n}: reports no allowlist head")),
            Some(a) => {
                if a.age_ms > max_age_ms {
                    f.push(format!(
                        "{n}: its allowlist read is {} ms old (max {max_age_ms})",
                        a.age_ms
                    ));
                }
                if let Some(e) = expect_epoch {
                    if a.epoch != e {
                        f.push(format!("{n}: allowlist epoch {} (expected {e})", a.epoch));
                    }
                }
                heads.push((n.as_str(), a));
            }
        }
    }
    if let Some((_, a0)) = heads.first() {
        if heads
            .iter()
            .any(|(_, a)| a.epoch != a0.epoch || a.digest != a0.digest)
        {
            let all: Vec<String> = heads
                .iter()
                .map(|(n, a)| format!("{n}=epoch {} digest {}", a.epoch, a.digest))
                .collect();
            f.push(format!(
                "the members disagree on the allowlist: {}",
                all.join(", ")
            ));
        }
        if f.is_empty() {
            return Ok((a0.epoch, a0.digest.clone()));
        }
    }
    Err(f)
}

/// `GET <api>/v1/system/status`, its `log` section.
pub async fn fetch_member(http: &reqwest::Client, api: &str) -> Result<MemberLog> {
    let base = api.trim_end_matches('/').trim_end_matches("/v1");
    let v: serde_json::Value = http
        .get(format!("{base}/v1/system/status"))
        .send()
        .await
        .with_context(|| format!("GET {base}/v1/system/status"))?
        .error_for_status()?
        .json()
        .await
        .context("the status body is not JSON")?;
    let log = v
        .get("log")
        .cloned()
        .context("the status has no `log` section")?;
    serde_json::from_value(log).context("the status `log` section does not parse")
}

/// Read every member; an unreadable member is a failure of its own (exit 2).
pub async fn fetch_all(members: &[String]) -> Result<Vec<(String, MemberLog)>> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let mut out = Vec::new();
    for m in members {
        out.push((m.clone(), fetch_member(&http, m).await?));
    }
    Ok(out)
}

/// `log-cut-preflight`: 0 PASS, 1 FAIL, 2 a member could not be read.
pub async fn cli_preflight(members: &[String], max_age_ms: u64) -> i32 {
    let reads = match fetch_all(members).await {
        Ok(r) => r,
        Err(e) => {
            println!("ERROR: {e:#}");
            return 2;
        }
    };
    match cut_verdict(&reads, max_age_ms) {
        Ok(c) => {
            println!(
                "PASS: {} members quiesced at one certified cut: seq {} chain_hash {} view_digest {}",
                reads.len(),
                c.seq,
                c.chain_hash,
                c.view_digest
            );
            0
        }
        Err(f) => {
            println!("FAIL:");
            for x in f {
                println!("  - {x}");
            }
            1
        }
    }
}

/// `log-allowlist-check`: 0 PASS, 1 FAIL, 2 a member could not be read.
pub async fn cli_allowlist_check(members: &[String], expect_epoch: Option<u64>) -> i32 {
    let reads = match fetch_all(members).await {
        Ok(r) => r,
        Err(e) => {
            println!("ERROR: {e:#}");
            return 2;
        }
    };
    match allowlist_verdict(&reads, expect_epoch, MAX_ALLOWLIST_AGE_MS) {
        Ok((epoch, digest)) => {
            println!(
                "PASS: {} members report allowlist epoch {epoch} digest {digest}",
                reads.len()
            );
            0
        }
        Err(f) => {
            println!("FAIL:");
            for x in f {
                println!("  - {x}");
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good(seq: u64) -> MemberLog {
        MemberLog {
            mode: "follow".into(),
            on: true,
            enclave_seq: seq,
            stored_seq: Some(seq),
            final_seq: Some(seq),
            quiesced: true,
            cut: Some(CutJson {
                seq,
                chain_hash: "c".repeat(64),
                view_digest: "d".repeat(64),
                read_while_quiesced: true,
                age_ms: 1_000,
                ..Default::default()
            }),
            allowlist: Some(AllowJson {
                epoch: 2,
                digest: "a".repeat(64),
                age_ms: 1_000,
            }),
            amnesic: Some(serde_json::json!(false)),
            amnesic_age_ms: Some(serde_json::json!(1_000)),
            withdrawals: Some(WithdrawalsJson {
                rows: 1,
                age_ms: 5_000,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn three() -> Vec<(String, MemberLog)> {
        ["n1", "n2", "n3"]
            .iter()
            .map(|n| (n.to_string(), good(40)))
            .collect()
    }

    /// One break per condition: the verdict fails and names exactly that condition on that node.
    fn fails_with(edit: impl FnOnce(&mut Vec<(String, MemberLog)>), needle: &str) {
        let mut m = three();
        edit(&mut m);
        let e = cut_verdict(&m, MAX_CUT_AGE_MS).expect_err(needle);
        assert!(
            e.iter().any(|x| x.contains(needle)),
            "want a failure naming {needle:?}, got {e:?}"
        );
    }

    #[test]
    fn three_quiesced_equal_certified_members_pass() {
        let c = cut_verdict(&three(), MAX_CUT_AGE_MS).unwrap();
        assert_eq!(c.seq, 40);
    }

    /// A withdrawal whose Payment landed but is not settled must not cross the cut: its settle proof
    /// needs that ledger's validations, which the upgrade does not carry (the rehearsal's pre-upgrade tec
    /// rows stayed pending after it). The gate fails closed when the sweep is absent or stale.
    #[test]
    fn landed_unsettled_withdrawals_refuse_the_cut() {
        fails_with(
            |m| m[1].1.withdrawals.as_mut().unwrap().landed_unsettled = 2,
            "n2: 2 withdrawal(s) landed on the ledger but not settled",
        );
        fails_with(
            |m| m[2].1.withdrawals.as_mut().unwrap().stranded = 1,
            "n3: 0 withdrawal(s) landed on the ledger but not settled, 1 stranded",
        );
        fails_with(
            |m| m[0].1.withdrawals = None,
            "n1: reports no withdrawal sweep",
        );
        fails_with(
            |m| m[0].1.withdrawals.as_mut().unwrap().age_ms = MAX_WITHDRAWAL_SWEEP_AGE_MS + 1,
            "n1: its last complete withdrawal sweep is",
        );
        // in-flight rows whose slot is not consumed yet are carried (the rehearsal resolves them on NEW)
        let mut m = three();
        m[0].1.withdrawals.as_mut().unwrap().rows = 5;
        m[0].1.withdrawals.as_mut().unwrap().age_ms = MAX_WITHDRAWAL_SWEEP_AGE_MS;
        assert!(cut_verdict(&m, MAX_CUT_AGE_MS).is_ok());
    }

    #[test]
    fn each_condition_fails_on_its_own() {
        fails_with(|m| m[1].1.quiesced = false, "n2: not quiesced");
        fails_with(
            |m| m[0].1.mode = "legacy".into(),
            "n1: not running the replicated log",
        );
        fails_with(|m| m[0].1.halted = Some(-69), "n1: halted");
        fails_with(|m| m[2].1.diverged = true, "n3: diverged");
        fails_with(|m| m[2].1.proposals_held = 1, "n3: holds 1 E8/E9");
        fails_with(|m| m[0].1.cut = None, "n1: no cut read");
        fails_with(
            |m| m[0].1.cut.as_mut().unwrap().read_while_quiesced = false,
            "n1: the cut read predates the quiesce",
        );
        fails_with(
            |m| m[1].1.cut.as_mut().unwrap().age_ms = MAX_CUT_AGE_MS + 1,
            "n2: the cut read is",
        );
        fails_with(
            |m| m[1].1.cut.as_mut().unwrap().builder_open = true,
            "n2: a batch builder is open",
        );
        fails_with(
            |m| m[1].1.cut.as_mut().unwrap().fenced = true,
            "n2: the enclave is fenced",
        );
        fails_with(|m| m[2].1.enclave_seq = 41, "n3: the enclave head moved");
        fails_with(
            |m| m[2].1.stored_seq = Some(39),
            "n3: the store's last batch",
        );
        fails_with(
            |m| m[0].1.final_seq = Some(39),
            "n1: the head batch 40 has no stored certificate",
        );
        fails_with(|m| m[0].1.final_seq = None, "no stored certificate");
        // across the members
        fails_with(
            |m| {
                m[2].1 = good(39);
            },
            "disagree on the seq",
        );
        fails_with(
            |m| m[1].1.cut.as_mut().unwrap().chain_hash = "e".repeat(64),
            "disagree on the chain hash",
        );
        fails_with(
            |m| m[1].1.cut.as_mut().unwrap().view_digest = "e".repeat(64),
            "disagree on the view digest",
        );
        fails_with(|m| m.truncate(1), "only 1 member");
        fails_with(|m| m[2].0 = "n1".into(), "the same member is given twice");
    }

    /// The follower-first freeze: the followers stopped at s-1 while the leader committed s, but the
    /// certificate for s never formed (no quorum of APPLIED shares reached it before the quiesce).
    /// Every member is quiesced with a fresh cut, yet there is no common certified cut: the leader's
    /// head batch has no stored certificate and the members disagree on the seq.
    #[test]
    fn a_follower_first_freeze_is_no_cut() {
        let mut m = three();
        // n1 led and committed 41 with no certificate; n2, n3 hold 40, certified
        m[0].1 = good(41);
        m[0].1.final_seq = Some(40);
        let e = cut_verdict(&m, MAX_CUT_AGE_MS).unwrap_err();
        assert!(
            e.iter()
                .any(|x| x.contains("n1: the head batch 41 has no stored certificate")),
            "{e:?}"
        );
        assert!(e.iter().any(|x| x.contains("disagree on the seq")), "{e:?}");
        assert!(
            !e.iter().any(|x| x.starts_with("n2") || x.starts_with("n3")),
            "the followers are each sound on their own: {e:?}"
        );
    }

    /// One member is behind by a batch that is certified (the others hold 41 with its
    /// certificate, it holds 40): every member is sound on its own, so only the cross-member check
    /// catches it.
    #[test]
    fn a_member_behind_by_a_certified_batch_is_no_cut() {
        let mut m: Vec<(String, MemberLog)> = ["n1", "n2", "n3"]
            .iter()
            .map(|n| (n.to_string(), good(41)))
            .collect();
        m[2].1 = good(40);
        let e = cut_verdict(&m, MAX_CUT_AGE_MS).unwrap_err();
        assert!(e.iter().any(|x| x.contains("disagree on the seq")), "{e:?}");
        assert!(
            !e.iter().any(|x| x.starts_with("n")),
            "no member fails on its own: {e:?}"
        );
    }

    /// Amnesia is fail-closed: only an explicit `false` from a fresh probe passes. Missing,
    /// `true`, garbage of any JSON type, and a missing, garbage or stale age each fail, and the
    /// section still parses (a garbage value is not a read error that hides which member).
    #[test]
    fn amnesia_fails_closed() {
        use serde_json::json;
        fails_with(|m| m[1].1.amnesic = None, "n2: reports no amnesia state");
        fails_with(|m| m[1].1.amnesic = Some(json!(true)), "n2: amnesic (");
        for garbage in [json!("false"), json!(0), json!(null), json!([]), json!({})] {
            fails_with(
                |m| m[0].1.amnesic = Some(garbage.clone()),
                "n1: its amnesia state is unreadable",
            );
        }
        fails_with(
            |m| m[2].1.amnesic_age_ms = None,
            "n3: the age of its amnesia state",
        );
        fails_with(
            |m| m[2].1.amnesic_age_ms = Some(json!("1")),
            "n3: the age of its amnesia state",
        );
        fails_with(
            |m| m[2].1.amnesic_age_ms = Some(json!(-1)),
            "n3: the age of its amnesia state",
        );
        fails_with(
            |m| m[2].1.amnesic_age_ms = Some(json!(MAX_CUT_AGE_MS + 1)),
            "n3: its amnesia state is",
        );
        // through the wire: garbage parses and fails as amnesic, it is not a read error
        let mut v = serde_json::to_value(good_json(40)).unwrap();
        v["amnesic"] = json!("no");
        let parsed: MemberLog = serde_json::from_value(v).unwrap();
        let m = vec![("a".into(), parsed), ("b".into(), good(40))];
        let e = cut_verdict(&m, MAX_CUT_AGE_MS).unwrap_err();
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].contains("a: its amnesia state is unreadable"), "{e:?}");
    }

    /// `good` as the status JSON an orchestrator serves.
    fn good_json(seq: u64) -> serde_json::Value {
        serde_json::json!({
            "mode": "follow", "on": true, "enclave_seq": seq, "stored_seq": seq, "final_seq": seq,
            "quiesced": true, "proposals_held": 0,
            "cut": {"seq": seq, "chain_hash": "c".repeat(64), "view_digest": "d".repeat(64),
                    "builder_open": false, "fenced": false, "read_while_quiesced": true, "age_ms": 1000},
            "allowlist": {"epoch": 2, "digest": "a".repeat(64), "age_ms": 1000},
            "amnesic": false, "amnesic_age_ms": 1000,
            "withdrawals": {"rows": 0, "landed_unsettled": 0, "stranded": 0, "age_ms": 1000}
        })
    }

    /// The producer's own serialization (LogHealth, what /v1/system/status serves) is what the gate
    /// reads: a recorded sweep parses into the fields the verdict checks, a landed row refuses the cut.
    #[test]
    fn the_sweep_the_status_serves_is_the_one_the_gate_reads() {
        let h = crate::log_node::LogHealth::new("follow");
        let read = |h: &crate::log_node::LogHealth| -> WithdrawalsJson {
            let v = serde_json::to_value(h.snapshot()).unwrap();
            serde_json::from_value(v["withdrawals"].clone()).unwrap()
        };
        assert!(serde_json::to_value(h.snapshot()).unwrap()["withdrawals"].is_null());
        h.record_withdrawal_sweep(3, 1, 0, Default::default());
        let w = read(&h);
        assert_eq!((w.rows, w.landed_unsettled, w.stranded), (3, 1, 0));
        assert!(w.age_ms < 5_000, "{w:?}");
        let mut m = three();
        m[0].1.withdrawals = Some(w);
        let e = cut_verdict(&m, MAX_CUT_AGE_MS).unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("n1: 1 withdrawal(s) landed")),
            "{e:?}"
        );
        h.record_withdrawal_sweep(3, 0, 0, Default::default());
        m[0].1.withdrawals = Some(read(&h));
        assert!(cut_verdict(&m, MAX_CUT_AGE_MS).is_ok());
    }

    #[test]
    fn the_status_json_passes_and_an_amnesic_one_does_not() {
        let ok: MemberLog = serde_json::from_value(good_json(40)).unwrap();
        let m = vec![("a".into(), ok.clone()), ("b".into(), ok)];
        assert!(cut_verdict(&m, MAX_CUT_AGE_MS).is_ok());
        let mut v = good_json(40);
        v.as_object_mut().unwrap().remove("amnesic");
        let missing: MemberLog = serde_json::from_value(v).unwrap();
        let m = vec![("a".into(), missing), ("b".into(), good(40))];
        let e = cut_verdict(&m, MAX_CUT_AGE_MS).unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("a: reports no amnesia state")),
            "{e:?}"
        );
    }

    #[test]
    fn an_orchestrator_without_the_tooling_fails() {
        let old: MemberLog = serde_json::from_value(serde_json::json!({
            "mode": "follow", "on": true, "enclave_seq": 40, "stored_seq": 40, "final_seq": 40
        }))
        .unwrap();
        let m = vec![("a".into(), old.clone()), ("b".into(), old)];
        let e = cut_verdict(&m, MAX_CUT_AGE_MS).unwrap_err();
        assert!(e.iter().any(|x| x.contains("not quiesced")), "{e:?}");
        assert!(
            e.iter().any(|x| x.contains("reports no amnesia state")),
            "{e:?}"
        );
    }

    #[test]
    fn the_allowlist_readback() {
        let m = three();
        assert_eq!(
            allowlist_verdict(&m, Some(2), MAX_CUT_AGE_MS).unwrap(),
            (2, "a".repeat(64))
        );
        assert!(allowlist_verdict(&m, None, MAX_CUT_AGE_MS).is_ok());
        let e = allowlist_verdict(&m, Some(3), MAX_CUT_AGE_MS).unwrap_err();
        assert_eq!(e.len(), 3, "each member at the wrong epoch: {e:?}");
        let mut d = three();
        d[1].1.allowlist.as_mut().unwrap().digest = "b".repeat(64);
        let e = allowlist_verdict(&d, None, MAX_CUT_AGE_MS).unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("disagree on the allowlist")),
            "{e:?}"
        );
        let mut d = three();
        d[2].1.allowlist = None;
        let e = allowlist_verdict(&d, None, MAX_CUT_AGE_MS).unwrap_err();
        assert!(
            e.iter()
                .any(|x| x.contains("n3: reports no allowlist head")),
            "{e:?}"
        );
        let mut d = three();
        d[0].1.allowlist.as_mut().unwrap().age_ms = MAX_CUT_AGE_MS * 10;
        assert!(
            allowlist_verdict(&d, None, MAX_CUT_AGE_MS).is_err(),
            "stale"
        );
    }

    // ── the crossing rule: a landed row may cross when the staged NEW settles it historically ──

    const NEW: [u8; 32] = [0x6e; 32];
    const OWN: [u8; 32] = [0x0d; 32];
    const K2: u8 = crate::log_entry::WD_FINALIZE_HISTORICAL;
    const K6: u8 = crate::log_entry::WD_ROLLBACK_FAILED_HISTORICAL;

    fn row(sequence: u32, kind: u8) -> CrossRow {
        CrossRow { sequence, kind }
    }

    /// What one member's orchestrator serves after a sweep and a staged read, parsed as the
    /// preflight parses it (status JSON, `log` section fields).
    type StagedRead = std::result::Result<([u8; 32], [u8; 32], bool), String>;

    fn served(
        landed: u64,
        stranded: u64,
        crossing: crate::log_node::SweepCrossing,
        staged: Option<StagedRead>,
    ) -> MemberLog {
        let h = crate::log_node::LogHealth::new("follow");
        h.record_withdrawal_sweep(4, landed, stranded, crossing);
        if let Some(r) = staged {
            h.record_staged("https://localhost:9089/v1", r);
        }
        let v = serde_json::to_value(h.snapshot()).unwrap();
        let mut m = good(40);
        m.withdrawals = Some(serde_json::from_value(v["withdrawals"].clone()).unwrap());
        m.staged = serde_json::from_value(v["staged"].clone()).unwrap();
        m
    }

    fn tec_row_provable(flag: bool) -> crate::log_node::SweepCrossing {
        crate::log_node::SweepCrossing {
            provable: vec![row(7, K6)],
            not_provable: vec![],
            kind6_flag: flag,
        }
    }

    fn all(m: MemberLog) -> Vec<(String, MemberLog)> {
        ["n1", "n2", "n3"]
            .iter()
            .map(|n| (n.to_string(), m.clone()))
            .collect()
    }

    fn refused(members: &[(String, MemberLog)], needle: &str) {
        let e = cut_verdict(members, MAX_CUT_AGE_MS).expect_err(needle);
        assert!(
            e.iter().any(|x| x.contains(needle)),
            "want a failure naming {needle:?}, got {e:?}"
        );
    }

    /// The deadlock case: a tec row whose ledger's validations are gone blocked the cut whatever
    /// NEW could do. Proven historically and with a staged NEW that advertises kind 6 on every
    /// member, it crosses; the served counts say why.
    #[test]
    fn a_landed_tec_row_crosses_once_the_staged_new_advertises_kind6() {
        let m = served(1, 0, tec_row_provable(true), Some(Ok((NEW, OWN, true))));
        let w = m.withdrawals.as_ref().unwrap();
        assert_eq!(w.crossable.as_deref(), Some(&[row(7, K6)][..]));
        assert_eq!(w.crossable_historical, Some(1));
        assert_eq!(w.blocked.as_deref(), Some(&[][..]));
        assert_eq!(cut_verdict(&all(m), MAX_CUT_AGE_MS).unwrap().seq, 40);
        // the same row from an orchestrator that does not report the split: blocks, as before
        let mut old = good(40);
        old.withdrawals.as_mut().unwrap().landed_unsettled = 1;
        refused(&all(old), "reports no crossing split");
    }

    #[test]
    fn a_landed_row_not_provable_historically_blocks() {
        let c = crate::log_node::SweepCrossing {
            provable: vec![],
            not_provable: vec![BlockedRow {
                sequence: 7,
                reason: "not provable historically: no recent ledger with a full quorum".into(),
            }],
            kind6_flag: true,
        };
        let m = served(1, 0, c, Some(Ok((NEW, OWN, true))));
        refused(
            &all(m),
            "seq 7: not provable historically: no recent ledger",
        );
    }

    #[test]
    fn a_tec_row_blocks_while_the_staged_new_lacks_kind6() {
        let m = served(1, 0, tec_row_provable(true), Some(Ok((NEW, OWN, false))));
        assert_eq!(
            m.withdrawals.as_ref().unwrap().crossable_historical,
            Some(0)
        );
        refused(&all(m), "does not advertise capabilities.wd_settle_kind6");
    }

    #[test]
    fn an_unreadable_absent_stale_or_own_staged_enclave_blocks() {
        let m = served(
            1,
            0,
            tec_row_provable(true),
            Some(Err("connection refused".into())),
        );
        refused(&all(m), "is unreadable: connection refused");
        let m = served(1, 0, tec_row_provable(true), None);
        refused(&all(m), "no staged-enclave read");
        let m = served(1, 0, tec_row_provable(true), Some(Ok((OWN, OWN, true))));
        refused(&all(m), "answers with this node's own enclave");
        // a stale read, as the preflight sees it (the member's own split was taken while fresh)
        let mut m = served(1, 0, tec_row_provable(true), Some(Ok((NEW, OWN, true))));
        m.staged.as_mut().unwrap().age_ms = MAX_STAGED_AGE_MS + 1;
        refused(&all(m), "staged-enclave read is");
    }

    #[test]
    fn a_tec_row_blocks_with_the_kind6_flag_off() {
        let m = served(1, 0, tec_row_provable(false), Some(Ok((NEW, OWN, true))));
        refused(&all(m), "needs --log-wd-kind5");
    }

    /// The preflight does not take a member's split on trust: its own staged read must support the
    /// rows it calls crossable, they must cover every landed/stranded row, and be historical kinds.
    #[test]
    fn the_preflight_rechecks_each_members_split() {
        let base = served(1, 0, tec_row_provable(true), Some(Ok((NEW, OWN, true))));
        let mut m = base.clone();
        m.staged.as_mut().unwrap().wd_settle_kind6 = false;
        refused(&all(m), "does not advertise capabilities.wd_settle_kind6");
        let mut m = base.clone();
        m.withdrawals.as_mut().unwrap().landed_unsettled = 2;
        refused(&all(m), "the split does not cover them");
        let mut m = base.clone();
        m.withdrawals.as_mut().unwrap().crossable = Some(vec![row(7, K6), row(7, K6)]);
        m.withdrawals.as_mut().unwrap().landed_unsettled = 2;
        refused(&all(m), "distinct 1");
        let mut m = base.clone();
        m.withdrawals.as_mut().unwrap().crossable = Some(vec![row(7, 1)]);
        refused(&all(m), "has no historical form");
        let mut m = base;
        m.withdrawals.as_mut().unwrap().stranded = 1;
        refused(&all(m), "the split does not cover them");
    }

    /// A stranded row never crosses: the sweep reports it blocked with why.
    #[test]
    fn a_stranded_row_blocks() {
        let c = crate::log_node::SweepCrossing {
            provable: vec![],
            not_provable: vec![BlockedRow {
                sequence: 9,
                reason: "stranded: no Payment landed at S".into(),
            }],
            kind6_flag: true,
        };
        let m = served(0, 1, c, Some(Ok((NEW, OWN, true))));
        refused(&all(m), "seq 9: stranded");
    }

    /// Consensus: every member must report the same crossable rows and the same staged NEW; one
    /// that sees nothing landed, sees it differently, stages another NEW, or is an older orchestrator
    /// blocks (the stricter reading wins).
    #[test]
    fn one_member_disagreeing_blocks() {
        let ok = served(1, 0, tec_row_provable(true), Some(Ok((NEW, OWN, true))));
        let with = |n2: MemberLog| {
            vec![
                ("n1".to_string(), ok.clone()),
                ("n2".to_string(), n2),
                ("n3".to_string(), ok.clone()),
            ]
        };
        refused(
            &with(good(40)),
            "the members disagree on the withdrawals crossing the cut",
        );
        let as_tes = served(
            1,
            0,
            crate::log_node::SweepCrossing {
                provable: vec![row(7, K2)],
                not_provable: vec![],
                kind6_flag: true,
            },
            Some(Ok((NEW, OWN, true))),
        );
        refused(&with(as_tes), "n2=[7:kind 2]");
        let other_new = served(
            1,
            0,
            tec_row_provable(true),
            Some(Ok(([0x77; 32], OWN, true))),
        );
        refused(&with(other_new), "the members disagree");
        let mut old = good(40);
        old.withdrawals.as_mut().unwrap().landed_unsettled = 1;
        refused(&with(old), "n2=[none reported]");
        // and all three alike passes
        assert!(cut_verdict(&with(ok.clone()), MAX_CUT_AGE_MS).is_ok());
    }

    /// A tes row without its ledger's buffered validations crosses only by the kind-2 rule: a
    /// historical proof built, and a readable staged NEW that is not this node's own enclave (no
    /// capability bit: kind 2 predates the capability map).
    #[test]
    fn a_tes_row_crosses_only_by_the_kind2_rule() {
        let tes = |provable: bool| crate::log_node::SweepCrossing {
            provable: if provable { vec![row(3, K2)] } else { vec![] },
            not_provable: if provable {
                vec![]
            } else {
                vec![BlockedRow {
                    sequence: 3,
                    reason: "not provable historically: XHWF proof build failed".into(),
                }]
            },
            kind6_flag: false,
        };
        // NEW without kind 6, flag off: a kind-2 row still crosses
        let m = served(1, 0, tes(true), Some(Ok((NEW, OWN, false))));
        assert!(cut_verdict(&all(m), MAX_CUT_AGE_MS).is_ok());
        refused(
            &all(served(1, 0, tes(false), Some(Ok((NEW, OWN, false))))),
            "seq 3: not provable historically",
        );
        refused(
            &all(served(1, 0, tes(true), Some(Err("refused".into())))),
            "is unreadable",
        );
        refused(
            &all(served(1, 0, tes(true), Some(Ok((OWN, OWN, true))))),
            "answers with this node's own enclave",
        );
    }

    #[test]
    fn member_split_routes_each_row() {
        let st = StagedJson {
            base: "b".into(),
            mrenclave: Some("6e".repeat(32)),
            own_mrenclave: Some("0d".repeat(32)),
            wd_settle_kind6: false,
            ..Default::default()
        };
        let np = [BlockedRow {
            sequence: 1,
            reason: "x".into(),
        }];
        let (c, b) = member_split(&[row(4, K6), row(3, K2), row(5, 1)], &np, Some(&st), true);
        assert_eq!(c, vec![row(3, K2)]);
        let seqs: Vec<u32> = b.iter().map(|x| x.sequence).collect();
        assert_eq!(seqs, vec![1, 4, 5]);
        assert!(b[1].reason.contains("wd_settle_kind6"));
        assert!(b[2].reason.contains("no historical form"));
        // the member's own split already blocks a kind-2 row without a usable staged NEW, and a
        // kind-6 row with the flag off (the preflight's re-check is a second line, not the only one)
        let (c, b) = member_split(&[row(3, K2)], &[], None, true);
        assert!(c.is_empty() && b[0].reason.contains("no staged-enclave read"));
        let own = StagedJson {
            mrenclave: Some("0d".repeat(32)),
            ..st.clone()
        };
        let (c, b) = member_split(&[row(3, K2)], &[], Some(&own), true);
        assert!(c.is_empty() && b[0].reason.contains("own enclave"));
        let k6 = StagedJson {
            wd_settle_kind6: true,
            ..st
        };
        assert_eq!(
            member_split(&[row(4, K6)], &[], Some(&k6), true).0,
            vec![row(4, K6)]
        );
        let (c, b) = member_split(&[row(4, K6)], &[], Some(&k6), false);
        assert!(c.is_empty() && b[0].reason.contains("--log-wd-kind5"));
    }

    #[test]
    fn the_free_slot_is_the_other_slot_port() {
        assert_eq!(
            staged_base("https://localhost:9088/v1").as_deref(),
            Some("https://localhost:9089/v1")
        );
        assert_eq!(
            staged_base("https://127.0.0.1:9089/v1").as_deref(),
            Some("https://127.0.0.1:9088/v1")
        );
        assert_eq!(staged_base("https://localhost:9443/v1"), None);
        assert_eq!(staged_base("https://localhost/v1"), None);
        assert_eq!(staged_base("not a url"), None);
    }
}
