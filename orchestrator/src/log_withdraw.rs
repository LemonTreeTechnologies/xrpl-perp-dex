//! #225 D16 E5/E6: withdrawals in replicated-log mode.
//!
//! The flow, end to end (enclave references at feat/225-bind-auth):
//!   1. The user signs `PERP_WITHDRAW_AUTH_v1` (crate::withdraw_auth) over escrow, account, drops,
//!      destination, tag, nonce and max_ledger: the same body the legacy `POST /v1/withdraw` takes.
//!   2. The producing leader builds the escrow Payment (Sequence S above both the escrow's account
//!      Sequence and the enclave's withdrawal high-water; LastLedgerSequence L = min(validated + 40,
//!      max_ledger)) and proposes it as E5 WITHDRAW_RESERVE, the for-signing Payment bytes and the
//!      authorisation in the side blob ([`prepare`]). Every member's enclave applies it the same way
//!      (perp_log.cpp `case PERP_LOG_WITHDRAW_RESERVE`): the authorisation verifies against the LOG's
//!      escrow, the user's XRP is debited into the pending row at S, valued at the batch pin.
//!   3. Once the batch is durable, the leader collects the members' signatures over exactly those
//!      bytes through the existing p2p co-sign relay. Under the log, the co-sign and check_and_sign
//!      ecalls are SIGN-ONLY (Enclave.cpp perp_withdraw_reserve_and_sign, `if (perp_log_mode())`):
//!      each signs only a Payment whose single-sign hash is the committed row's at S for that user
//!      (perp_withdraw.cpp perp_withdraw_sign_only), and changes nothing.
//!   4. The leader submits the multisigned Payment, retrying until L passes ([`WithdrawPayout`]).
//!   5. Every member's reconcile sweep (crate::withdrawal_reconcile::reconcile_sweep_log) reads its
//!      enclave's pending rows, builds the SPV proof of each row's fate (landed: finalize, kind 1, or
//!      historical, kind 2; a different tx at S: R-a, kind 3; expired past L: R-b, kind 4; the row's
//!      own Payment included at S but failed with a tec result: R-f, kind 5) and pools
//!      it here ([`SettlePool`]); the producing leader carries pooled proofs into its batches as E6
//!      WITHDRAW_SETTLE entries. The legacy settle ecalls are refused under the log
//!      (REFUSE_IF_LOG_MODE).
//!
//! Liveness: a proof the enclave refuses for a reason that may clear (the latch, the pin window,
//! R-b not yet past L, a quorum or inclusion transient) is kept and tried again; a row stays in the
//! enclave's listing until an E6 settles it, so the sweep re-offers a fresh proof every pass, and even
//! a refusal taken as permanent only backs the row off for [`DROP_BACKOFF`], never forever.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;

use crate::log_entry::{
    WD_FINALIZE, WD_FINALIZE_HISTORICAL, WD_ROLLBACK_EXPIRED, WD_ROLLBACK_FAILED,
    WD_ROLLBACK_FAILED_HISTORICAL, WD_ROLLBACK_STOLEN,
};
use crate::withdrawal::WithdrawRequest;

/// L = validated + this, as the legacy path (withdrawal.rs WITHDRAWAL_LAST_LEDGER_WINDOW).
pub const LAST_LEDGER_WINDOW: u64 = 40;

/// What the leader proposes for one request, and what the payout needs after the commit.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    pub entry: Vec<u8>,
    pub blob: Vec<u8>,
    pub tx_json: serde_json::Value,
    pub sequence: u32,
    pub last_ledger: u32,
    pub amount_fp8: u64,
    pub user_id: String,
    pub auth: crate::withdraw_auth::WithdrawAuth,
}

/// The escrow Sequence for a new withdrawal: the escrow's next account Sequence, but above every
/// slot the enclave has reserved (`S <= high_water` is refused -59, perp_accounting.cpp:436), so a
/// second withdrawal while the first is in flight takes the next slot instead of colliding at S.
pub fn next_sequence(account_seq: u32, high_water: u32) -> Option<u32> {
    let above = high_water.checked_add(1)?;
    Some(account_seq.max(above))
}

/// L for the Payment: the legacy rule (withdrawal.rs) — validated + 40, never past the user's
/// max_ledger, and at least two ledgers ahead or it cannot land.
pub fn last_ledger(validated: u64, max_ledger: u32) -> Result<u32, String> {
    let l = validated
        .checked_add(LAST_LEDGER_WINDOW)
        .and_then(|l| u32::try_from(l).ok())
        .ok_or("LastLedgerSequence overflows")?
        .min(max_ledger);
    if u64::from(l) < validated.saturating_add(2) {
        return Err(format!(
            "the withdrawal authorisation expires at ledger {max_ledger}, too close to the current \
             {validated} to land; sign a new one"
        ));
    }
    Ok(l)
}

fn hex33(s: &str) -> Result<[u8; 33], String> {
    let v = hex::decode(s.trim_start_matches("0x")).map_err(|_| "user_pubkey is not hex")?;
    v.try_into()
        .map_err(|_| "user_pubkey must be 33 bytes".into())
}

/// The E5 entry and blob for one request, from what the chain and the enclave said (pure).
pub fn prepare(
    req: &WithdrawRequest,
    escrow: &str,
    quorum: usize,
    account_seq: u32,
    high_water: u32,
    validated: u64,
) -> Result<Prepared, String> {
    if !req.destination.starts_with('r') || req.destination.len() < 25 || req.destination.len() > 35
    {
        return Err("invalid XRPL destination address".into());
    }
    let auth = req.auth.clone().ok_or(
        "withdrawal authorisation required: user_pubkey, user_sig, auth_nonce, max_ledger",
    )?;
    let nonce = auth
        .validate_shape()
        .map_err(|e| format!("invalid withdrawal authorisation: {e:#}"))?;
    let drops = crate::withdraw_auth::xrp_to_drops(&req.amount).map_err(|e| format!("{e:#}"))?;
    if drops == 0 {
        return Err("amount must be positive".into());
    }
    let amount_fp8 = drops
        .checked_mul(100)
        .ok_or("withdrawal amount overflows fp8")?;
    let last_ledger = last_ledger(validated, auth.max_ledger)?;
    let sequence = next_sequence(account_seq, high_water).ok_or("escrow Sequence overflows")?;
    let fee = (quorum as u64)
        .checked_add(1)
        .and_then(|n| n.checked_mul(12))
        .ok_or("fee overflows")?;
    let tx_json = crate::withdrawal::unsigned_payment(
        escrow,
        &req.destination,
        req.destination_tag,
        drops,
        fee,
        sequence,
        last_ledger,
    );
    let tx = crate::withdrawal::for_signing_blob(&tx_json).map_err(|e| format!("{e:#}"))?;
    let sig =
        hex::decode(auth.user_sig.trim_start_matches("0x")).map_err(|_| "user_sig is not hex")?;
    let blob = crate::log_entry::wd_reserve_blob(&crate::log_entry::WithdrawReserve {
        tx,
        user_id: req.user_id.clone(),
        pubkey: hex33(&auth.user_pubkey)?,
        sig,
        nonce,
        max_ledger: auth.max_ledger,
    })
    .map_err(|e| format!("{e:#}"))?;
    Ok(Prepared {
        entry: crate::log_entry::encode_wd_reserve(&blob),
        blob,
        tx_json,
        sequence,
        last_ledger,
        amount_fp8,
        user_id: req.user_id.clone(),
        auth,
    })
}

/// What the chain and this node's enclave say before a Payment is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainRead {
    /// the escrow's next account Sequence
    pub account_seq: u32,
    /// the latest validated ledger index
    pub validated: u64,
    /// the enclave's withdrawal high-water (the highest S it ever reserved)
    pub high_water: u32,
}

/// What the destination account says, read just before the reserve. A Payment the ledger would
/// include but fail (tec*) still consumes an escrow Sequence and delivers nothing, so the known
/// destination-side causes are refused here, before anything is reserved, with a clear message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DestRead {
    /// the destination AccountRoot exists in the validated ledger
    pub exists: bool,
    /// its AccountRoot Flags (0 when it does not exist)
    pub flags: u32,
    /// the base account reserve in drops (validated ledger)
    pub reserve_base_drops: u64,
    /// `deposit_authorized(escrow -> destination)`: false only when DepositAuth blocks the escrow
    pub escrow_authorized: bool,
}

/// lsfRequireDestTag
pub const LSF_REQUIRE_DEST_TAG: u32 = 0x0002_0000;
/// lsfDepositAuth
pub const LSF_DEPOSIT_AUTH: u32 = 0x0100_0000;

/// Why a Payment of `drops` to this destination would be included but fail, or None (pure).
/// Covers tecNO_DST_INSUF_XRP, tecDST_TAG_NEEDED and tecNO_PERMISSION (DepositAuth). It is a
/// mitigation: a destination can still change between this read and the landing, and an
/// under-funded escrow (tecUNFUNDED_PAYMENT) is not a destination property.
pub fn dest_refusal(d: &DestRead, has_tag: bool, drops: u64) -> Option<String> {
    if !d.exists {
        if drops < d.reserve_base_drops {
            return Some(format!(
                "the destination account does not exist and {drops} drops is below the {} drops \
                 account reserve needed to create it: the Payment would fail (tecNO_DST_INSUF_XRP)",
                d.reserve_base_drops
            ));
        }
        return None;
    }
    if d.flags & LSF_REQUIRE_DEST_TAG != 0 && !has_tag {
        return Some(
            "the destination requires a destination tag and none was given: the Payment would \
             fail (tecDST_TAG_NEEDED)"
                .into(),
        );
    }
    if d.flags & LSF_DEPOSIT_AUTH != 0 && !d.escrow_authorized {
        return Some(
            "the destination has DepositAuth and has not preauthorised the escrow: the Payment \
             would fail (tecNO_PERMISSION)"
                .into(),
        );
    }
    None
}

#[async_trait]
pub trait WithdrawChain: Send + Sync {
    async fn read(&self) -> Result<ChainRead>;
    /// The destination's state for `dest_refusal`; an error refuses the withdrawal (fail closed).
    async fn dest(&self, destination: &str) -> Result<DestRead>;
}

/// After E5 is durable: collect the signatures and submit (it owns its retries).
#[async_trait]
pub trait WithdrawPayout: Send + Sync {
    async fn pay(&self, p: Prepared);
}

/// The log API's withdrawal parts. Without them `POST /v1/withdraw` is refused BEFORE anything is
/// reserved: a reserve nobody will sign would only debit the user until L passes.
pub struct LogWithdraw {
    pub escrow: String,
    pub quorum: usize,
    pub chain: Arc<dyn WithdrawChain>,
    pub payout: Arc<dyn WithdrawPayout>,
}

/// The XRPL endpoint for the escrow's Sequence and the validated ledger, this node's enclave for the
/// high-water.
pub struct XrplChain {
    pub xrpl_url: String,
    pub escrow: String,
    pub perp: crate::perp_client::PerpClient,
}

#[async_trait]
impl WithdrawChain for XrplChain {
    async fn read(&self) -> Result<ChainRead> {
        let account_seq =
            crate::withdrawal::fetch_account_sequence(&self.xrpl_url, &self.escrow).await?;
        let validated = crate::unl_policy::own_validated_ledger(&self.xrpl_url).await?;
        let high_water = self
            .perp
            .list_pending_withdrawals()
            .await?
            .ok_or_else(|| anyhow::anyhow!("the enclave has no pending-withdrawal listing"))?
            .high_water;
        Ok(ChainRead {
            account_seq,
            validated,
            high_water,
        })
    }

    async fn dest(&self, destination: &str) -> Result<DestRead> {
        read_dest(&self.xrpl_url, &self.escrow, destination).await
    }
}

async fn xrpl_rpc(
    xrpl_url: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let resp: serde_json::Value = http
        .post(xrpl_url)
        .json(&serde_json::json!({"method": method, "params": [params]}))
        .send()
        .await
        .with_context(|| format!("{method} request"))?
        .json()
        .await
        .with_context(|| format!("{method} response"))?;
    Ok(resp["result"].clone())
}

/// The destination's AccountRoot, the base reserve and DepositAuth for the escrow, all at the
/// validated ledger. "Account not found" is an answer (exists=false); any other failure is an error.
pub async fn read_dest(xrpl_url: &str, escrow: &str, destination: &str) -> Result<DestRead> {
    let st = xrpl_rpc(xrpl_url, "server_state", serde_json::json!({})).await?;
    let reserve_base_drops = st["state"]["validated_ledger"]["reserve_base"]
        .as_u64()
        .context("server_state has no validated_ledger.reserve_base")?;
    let ai = xrpl_rpc(
        xrpl_url,
        "account_info",
        serde_json::json!({"account": destination, "ledger_index": "validated"}),
    )
    .await?;
    if ai["error"].as_str() == Some("actNotFound") {
        return Ok(DestRead {
            exists: false,
            flags: 0,
            reserve_base_drops,
            escrow_authorized: true,
        });
    }
    if let Some(e) = ai["error"].as_str() {
        anyhow::bail!("account_info for the destination failed: {e}");
    }
    let flags = ai["account_data"]["Flags"]
        .as_u64()
        .and_then(|f| u32::try_from(f).ok())
        .context("account_info has no Flags")?;
    let escrow_authorized = if flags & LSF_DEPOSIT_AUTH != 0 {
        let da = xrpl_rpc(
            xrpl_url,
            "deposit_authorized",
            serde_json::json!({"source_account": escrow, "destination_account": destination,
                               "ledger_index": "validated"}),
        )
        .await?;
        da["deposit_authorized"]
            .as_bool()
            .context("deposit_authorized has no answer")?
    } else {
        true
    };
    Ok(DestRead {
        exists: true,
        flags,
        reserve_base_drops,
        escrow_authorized,
    })
}

/// The p2p co-sign relay (every member, this one included, signs through its own enclave's
/// sign-only path) and `submit_multisigned`, retried until the Payment's L passes.
pub struct RelayPayout {
    pub signers: crate::withdrawal::SignersConfig,
    pub signing_tx: tokio::sync::mpsc::Sender<crate::p2p::SigningRelay>,
    pub xrpl_url: String,
    pub retry: Duration,
}

#[async_trait]
impl WithdrawPayout for RelayPayout {
    async fn pay(&self, p: Prepared) {
        let (signers, stx, url, retry) = (
            self.signers.clone(),
            self.signing_tx.clone(),
            self.xrpl_url.clone(),
            self.retry,
        );
        tokio::spawn(async move {
            let attempt = || {
                crate::withdrawal::collect_and_submit(
                    &signers,
                    &p.tx_json,
                    &p.user_id,
                    p.amount_fp8,
                    &p.auth,
                    &stx,
                    &url,
                )
            };
            let past_l = || async {
                crate::unl_policy::own_validated_ledger(&url)
                    .await
                    .is_ok_and(|v| v > u64::from(p.last_ledger))
            };
            payout_loop(attempt, past_l, retry, p.sequence).await;
        });
    }
}

/// Try until one submission is accepted or the Payment can no longer land (then E6 R-b refunds it).
/// A member that has not applied the E5 batch yet refuses to sign (-126): a later attempt succeeds.
pub async fn payout_loop<A, AF, P, PF>(
    attempt: A,
    past_l: P,
    retry: Duration,
    sequence: u32,
) -> bool
where
    A: Fn() -> AF,
    AF: std::future::Future<Output = Result<String>>,
    P: Fn() -> PF,
    PF: std::future::Future<Output = bool>,
{
    loop {
        match attempt().await {
            Ok(hash) => {
                tracing::info!(sequence, tx = %hash, "log withdrawal: Payment submitted");
                return true;
            }
            Err(e) => {
                if past_l().await {
                    tracing::warn!(
                        sequence,
                        error = %format!("{e:#}"),
                        "log withdrawal: not submitted before L; the reserve is refunded by E6 (R-b)"
                    );
                    return false;
                }
                tracing::warn!(sequence, error = %format!("{e:#}"), "log withdrawal: payout failed; retrying");
            }
        }
        tokio::time::sleep(retry).await;
    }
}

// ── E6: the settle pool ─────────────────────────────────────────────────────────────────────────

/// E6 refusals are banded `PERP_LOG_WDS_RC(rc)` = -3000 + rc (perp_log.h:212-220); the settle codes
/// are perp_withdraw_spv.h:44-52.
pub mod rc {
    /// no row at S: settled already (a repeat is not a new fact)
    pub const NO_ROW: i64 = -3000;
    pub const LATCH_SET: i64 = -3015;
    /// finalize: a DIFFERENT tx holds S (the R-a case)
    pub const DIFFERENT_CONTENT: i64 = -3069;
    pub const QUORUM_FLOOR: i64 = -3071;
    /// R-a: the tx at S IS the row's payment (it landed: finalize)
    pub const RA_ON_LANDED: i64 = -3072;
    /// R-b: the proof's ledger is not past L yet
    pub const RB_NOT_PAST_L: i64 = -3074;
    /// below the pinned ledger
    pub const BELOW_PIN: i64 = -3077;
    /// above the pin window (an E2 re-anchor moves it)
    pub const ABOVE_WINDOW: i64 = -3081;
    pub const NOT_IN_TREE: i64 = -3087;
    /// R-f (kind 5 or 6): the tx at S succeeded (tes): it is a finalize
    pub const RF_ON_LANDED: i64 = -3172;
    /// R-f: the tx at S carries a result that is neither tes nor tec
    pub const RF_NOT_TEC: i64 = -3173;
    /// finalize / R-a: the tx at S did not succeed (-200 + XRPL_SPV_ERR_TX_FAILED, banded)
    pub const TX_FAILED: i64 = -3221;
    /// SPV transients, -200 + (-12..=-8), banded
    pub const SPV_TRANSIENT: std::ops::RangeInclusive<i64> = -3212..=-3208;
    /// PERP_LOG_TRUST_UNSET
    pub const TRUST_UNSET: i64 = -74;
    /// overflow, the latch tripped (passes through unbanded)
    pub const OVERFLOW: i64 = -17;
}

pub const MAX_POOLED: usize = 256;
/// A proof refused for a reason that may clear waits this long before it is tried again.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);
/// A row whose proof was refused for good is not re-offered for this long (the sweep then offers a
/// freshly built proof: nothing is dropped forever).
pub const DROP_BACKOFF: Duration = Duration::from_secs(600);
/// The high-water trigger proposes at most one R-b per this interval while its condition holds.
pub const TRIGGER_EVERY: Duration = Duration::from_secs(300);

/// What the enclave's answer at `add` means for a pooled settle proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleVerdict {
    /// in the batch: the row settles when it applies
    Carried,
    /// no row at S: already settled
    Gone,
    /// kept, tried again after [`RETRY_AFTER`]
    Retry,
    /// the same proof, as another kind, at once (finalize ⇄ R-a)
    Flip(u8),
    /// the landed tx's ledger is below the pin: the sweep must build the historical proof
    NeedsHistorical,
    /// refused for good: the row backs off [`DROP_BACKOFF`]; it needs an operator if it persists
    Dropped,
}

pub fn settle_verdict(kind: u8, answer: Result<(), i64>) -> SettleVerdict {
    match answer {
        Ok(()) => SettleVerdict::Carried,
        Err(rc::NO_ROW) => SettleVerdict::Gone,
        Err(rc::DIFFERENT_CONTENT) if kind == WD_FINALIZE => {
            SettleVerdict::Flip(WD_ROLLBACK_STOLEN)
        }
        Err(rc::RA_ON_LANDED) if kind == WD_ROLLBACK_STOLEN => SettleVerdict::Flip(WD_FINALIZE),
        // finalize ⇄ R-f: the enclave read the tx's result from the proof itself
        Err(rc::TX_FAILED) if kind == WD_FINALIZE => SettleVerdict::Flip(WD_ROLLBACK_FAILED),
        Err(rc::RF_ON_LANDED) if kind == WD_ROLLBACK_FAILED => SettleVerdict::Flip(WD_FINALIZE),
        // the same pair proven historically (XHWF): kind 2 ⇄ kind 6
        Err(rc::TX_FAILED) if kind == WD_FINALIZE_HISTORICAL => {
            SettleVerdict::Flip(WD_ROLLBACK_FAILED_HISTORICAL)
        }
        Err(rc::RF_ON_LANDED) if kind == WD_ROLLBACK_FAILED_HISTORICAL => {
            SettleVerdict::Flip(WD_FINALIZE_HISTORICAL)
        }
        // a result outside tes/tec is a fact about the tx, not a transient: for an operator
        Err(rc::RF_NOT_TEC) => SettleVerdict::Dropped,
        Err(rc::BELOW_PIN) if kind == WD_FINALIZE => SettleVerdict::NeedsHistorical,
        // a failed Payment below the pin: R-f's historical form (kind 6) is built by the sweep
        Err(rc::BELOW_PIN) if kind == WD_ROLLBACK_FAILED => SettleVerdict::NeedsHistorical,
        Err(
            rc::LATCH_SET
            | rc::QUORUM_FLOOR
            | rc::RB_NOT_PAST_L
            | rc::ABOVE_WINDOW
            | rc::NOT_IN_TREE
            | rc::TRUST_UNSET
            | rc::OVERFLOW,
        ) => SettleVerdict::Retry,
        // an R-b proof below the pin is rebuilt at a fresh ledger by the next sweep
        Err(rc::BELOW_PIN) if kind == WD_ROLLBACK_EXPIRED => SettleVerdict::Retry,
        Err(c) if rc::SPV_TRANSIENT.contains(&c) => SettleVerdict::Retry,
        Err(_) => SettleVerdict::Dropped,
    }
}

/// [`settle_verdict`] under the kind-5 gate (`--log-wd-kind5`). With kind 5 off, a finalize the
/// enclave refuses as not succeeded (the Payment was included with a tec result) is NOT flipped to
/// R-f: it is dropped and backs off, exactly as before R-f existed, and the row waits for an operator.
/// Everything else is the ungated verdict.
/// The operator flag (`--log-wd-kind5`) AND this node's enclave capability. Necessary, not
/// sufficient: [`SettlePool::kind5`] also requires every other member verified capable
/// ([`MemberCaps`]). Either one missing keeps the pre-R-f handling.
pub fn kind5_enabled(flag: bool, enclave_capable: bool) -> bool {
    flag && enclave_capable
}

/// How often a node re-reads its own enclave's `/version` capability and gossips it to the members.
pub const CAPS_EVERY: Duration = Duration::from_secs(10);

/// A capability claim older than this is unknown, so kind 5 is off. Three claim periods
/// ([`CAPS_EVERY`]): two lost gossip messages or two failed `/version` reads in a row do not turn
/// kind 5 off, a third does. It also bounds how long a member whose enclave was swapped for one
/// without R-f can still be believed capable: at most this plus one read period (40 s). A wrong
/// "capable" costs liveness, not state: an enclave without R-f refuses a kind-5 settle entry as
/// MALFORMED (it never fences on it, `perp_log.cpp` `wd_kind_ok`), so that member stops applying
/// until the batch is replaced; it does not diverge.
pub const CAPS_MAX_AGE: Duration = Duration::from_secs(30);

/// Why kind 5 may not be offered across the members, or `Ok` when every other member said it is
/// capable within [`CAPS_MAX_AGE`].
///
/// The claim is each member orchestrator's report of its own enclave's `/version`
/// `capabilities.wd_settle_kind5`, gossiped over the member-authenticated log transport (only a
/// configured member's PeerId is heard). The 234-byte (PERPLOG3) head reports were considered and
/// not used: they carry no capability bit (their length is the allowlist pin, `perp_log.h`), so
/// "a v3 report implies R-f" holds only because the enclave commit that introduced v3 reports
/// descends from the one that introduced kind 5 — a fact of history that a later build could break
/// without changing the report; and a member collects peers' reports only while it rejoins, so in
/// steady state there is no recent report to read.
#[derive(Debug, Default, Clone)]
pub struct MemberCaps {
    /// The other members (this node's own capability is checked separately). Empty until set: no
    /// member set known means no kind 5.
    members: Vec<libp2p::PeerId>,
    seen: HashMap<libp2p::PeerId, (bool, Instant)>,
    /// Kind-6 claims ([`crate::log_wire::LogGossip::CapsKind6`]), kept apart from the kind-5 ones: a
    /// member running an orchestrator that predates kind 6 never sends one, so it stays unknown here
    /// (not capable) while its kind-5 claim still counts.
    seen6: HashMap<libp2p::PeerId, (bool, Instant)>,
}

impl MemberCaps {
    pub fn set_members(&mut self, members: Vec<libp2p::PeerId>) {
        self.seen.retain(|p, _| members.contains(p));
        self.seen6.retain(|p, _| members.contains(p));
        self.members = members;
    }

    /// A claim from `author`; one from outside the members is ignored. Returns whether it was taken.
    pub fn record(&mut self, author: libp2p::PeerId, capable: bool, now: Instant) -> bool {
        if !self.members.contains(&author) {
            return false;
        }
        self.seen.insert(author, (capable, now));
        true
    }

    /// A kind-6 claim from `author`; one from outside the members is ignored.
    pub fn record_kind6(&mut self, author: libp2p::PeerId, capable: bool, now: Instant) -> bool {
        if !self.members.contains(&author) {
            return false;
        }
        self.seen6.insert(author, (capable, now));
        true
    }

    /// `Ok` only when the member set is known and every member's latest claim is `true` and no
    /// older than [`CAPS_MAX_AGE`]; otherwise the first reason it is not.
    pub fn all_capable(&self, now: Instant) -> std::result::Result<(), String> {
        self.all_capable_in(&self.seen, 5, now)
    }

    /// [`Self::all_capable`] for kind 6: every member's latest kind-6 claim is `true` and recent.
    pub fn all_capable_kind6(&self, now: Instant) -> std::result::Result<(), String> {
        self.all_capable_in(&self.seen6, 6, now)
    }

    fn all_capable_in(
        &self,
        seen: &HashMap<libp2p::PeerId, (bool, Instant)>,
        kind: u8,
        now: Instant,
    ) -> std::result::Result<(), String> {
        if self.members.is_empty() {
            return Err("the member set is not known".into());
        }
        for m in &self.members {
            match seen.get(m) {
                None => {
                    return Err(format!(
                        "member {m} has not reported its kind-{kind} capability"
                    ))
                }
                Some((false, _)) => {
                    return Err(format!(
                        "member {m} reports its enclave cannot settle kind {kind}"
                    ))
                }
                Some((true, at)) => {
                    let age = now.saturating_duration_since(*at);
                    if age > CAPS_MAX_AGE {
                        return Err(format!(
                            "member {m}'s kind-{kind} capability report is {}s old (max {}s)",
                            age.as_secs(),
                            CAPS_MAX_AGE.as_secs()
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// [`settle_verdict`] under the kind-5 and kind-6 gates.
///
/// - A flip to kind 5 with kind 5 off is dropped (the pre-R-f handling, unchanged).
/// - A flip to kind 6 (a historical finalize whose Payment failed) with kind 6 off is HELD, not
///   dropped, while kind 5 is on: the row is taken out of the pool and marked as wanting the
///   historical form ([`SettleVerdict::NeedsHistorical`]), so each sweep pass rebuilds it and, while
///   kind 6 is still off cluster-wide, logs the deferral and leaves the row pending — the same
///   handling as an R-f the sweep cannot prove yet. As soon as every member reports kind 6 the next
///   pass offers it. `Dropped` would instead back the row off for [`DROP_BACKOFF`] and re-offer the
///   historical finalize, which the enclave refuses again: nothing gained, ten minutes lost.
/// - With kind 5 off too (the flag is off) a historical finalize refused as not succeeded is
///   dropped, exactly as it was before kind 6 existed.
pub fn settle_verdict_gated(
    kind: u8,
    answer: Result<(), i64>,
    kind5: bool,
    kind6: bool,
) -> SettleVerdict {
    match settle_verdict(kind, answer) {
        SettleVerdict::Flip(WD_ROLLBACK_FAILED) if !kind5 => SettleVerdict::Dropped,
        SettleVerdict::Flip(WD_ROLLBACK_FAILED_HISTORICAL) if !kind5 => SettleVerdict::Dropped,
        SettleVerdict::Flip(WD_ROLLBACK_FAILED_HISTORICAL) if !kind6 => {
            SettleVerdict::NeedsHistorical
        }
        v => v,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOffered {
    New,
    /// a fresher proof for a pooled S (it keeps any retry wait)
    Replaced,
    /// S is backing off after a refusal for good
    BackingOff,
    Full,
    /// a kind-5 (R-f) proof while kind 5 is off on this node: not pooled
    Gated,
}

#[derive(Debug, Clone)]
struct SettleItem {
    kind: u8,
    blob: Vec<u8>,
    retry_at: Option<Instant>,
}

/// One proof for the next batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleLead {
    pub sequence: u32,
    pub kind: u8,
    pub entry: Vec<u8>,
    pub blob: Vec<u8>,
}

/// The E6 proofs this node's sweep built, one per escrow Sequence, lowest S first.
#[derive(Debug, Default)]
pub struct SettlePool {
    /// Upgrade tooling: whether this node proposes kind 5 (R-f, WD_ROLLBACK_FAILED). Off by default
    /// (`--log-wd-kind5`): an enclave that predates R-f refuses kind 5, and a member that predates it
    /// cannot apply a batch that carries one. Turn it on only once every member runs an R-f-capable
    /// enclave. Off, a tec-failed row is handled as before R-f (a finalize the enclave refuses, then a
    /// back-off and an operator).
    kind5: bool,
    /// Whether this node's enclave says it settles kind 5 (`/version` `capabilities.wd_settle_kind5`;
    /// a missing key is false). Kind 5 is used only with the flag AND this, so a flag turned on ahead
    /// of the enclave swap stays inert until the enclave can apply it. Re-read every [`CAPS_EVERY`].
    enclave_kind5: bool,
    /// When `enclave_kind5` was last read; older than [`CAPS_MAX_AGE`] it counts as false.
    enclave_kind5_at: Option<Instant>,
    /// Whether this node's enclave says it settles kind 6 (R-f proven historically, `/version`
    /// `capabilities.wd_settle_kind6`; a missing key is false). Kind 6 rides the same flag as kind 5
    /// and is used only while kind 5 is, this is on, and every other member claims kind 6 too.
    enclave_kind6: bool,
    /// When `enclave_kind6` was last read; older than [`CAPS_MAX_AGE`] it counts as false.
    enclave_kind6_at: Option<Instant>,
    /// The other members' claims: kind 5 is offered only when all of them are capable.
    peers: MemberCaps,
    items: BTreeMap<u32, SettleItem>,
    backoff: HashMap<u32, Instant>,
    historical: std::collections::HashSet<u32>,
    /// The high-water trigger's R-b in flight, by the escrow Sequence P it proves (no row holds P).
    trigger: Option<u32>,
    /// No new trigger before this (at most one per [`TRIGGER_EVERY`]).
    trigger_next: Option<Instant>,
}

impl SettlePool {
    /// A pool with the kind-5 gate set as configured.
    /// This orchestrator's `--log-wd-kind5` (kinds 5 and 6 ride it).
    pub fn flag(&self) -> bool {
        self.kind5
    }

    pub fn new(kind5: bool) -> Self {
        SettlePool {
            kind5,
            ..Default::default()
        }
    }

    /// Kind 5 is in use now ([`Self::kind5_at`]).
    pub fn kind5(&self) -> bool {
        self.kind5_at(Instant::now())
    }

    /// Kind 5 is in use: the operator flag, this node's enclave capability read within
    /// [`CAPS_MAX_AGE`], and every other member verified capable ([`MemberCaps::all_capable`]).
    /// Fail-closed: an unknown, stale or missing member, or a stale own read, turns it off.
    pub fn kind5_at(&self, now: Instant) -> bool {
        self.kind5_blocker(now).is_none()
    }

    /// Why kind 5 is off at `now`, or `None` when it is on.
    pub fn kind5_blocker(&self, now: Instant) -> Option<String> {
        if !self.kind5 {
            return Some("the flag is off (--log-wd-kind5)".into());
        }
        if !self.own_claim(now) {
            return Some("this node's enclave has not reported wd_settle_kind5 recently".into());
        }
        self.members_verified(now).err()
    }

    /// Kind 6 (R-f proven historically) is in use: kind 5 is ([`Self::kind5_at`]: the flag, this
    /// node's kind-5 read, every member's kind-5 claim), AND this node's enclave reported kind 6
    /// within [`CAPS_MAX_AGE`], AND every other member claimed kind 6 within it
    /// ([`MemberCaps::all_capable_kind6`]). Fail-closed like kind 5.
    pub fn kind6_at(&self, now: Instant) -> bool {
        self.kind6_blocker(now).is_none()
    }

    /// Why kind 6 is off at `now`, or `None` when it is on.
    pub fn kind6_blocker(&self, now: Instant) -> Option<String> {
        if let Some(why) = self.kind5_blocker(now) {
            return Some(format!("kind 5 is off: {why}"));
        }
        if !self.own_claim_kind6(now) {
            return Some("this node's enclave has not reported wd_settle_kind6 recently".into());
        }
        self.peers.all_capable_kind6(now).err()
    }

    /// What this node gossips as its kind-6 claim: its enclave's capability, if read recently.
    pub fn own_claim_kind6(&self, now: Instant) -> bool {
        self.enclave_kind6
            && self
                .enclave_kind6_at
                .is_some_and(|t| now.saturating_duration_since(t) <= CAPS_MAX_AGE)
    }

    /// Record this node's enclave's kind-6 capability; returns whether [`Self::kind6`] changed.
    pub fn set_enclave_kind6(&mut self, capable: bool) -> bool {
        self.set_enclave_kind6_at(capable, Instant::now())
    }

    pub fn set_enclave_kind6_at(&mut self, capable: bool, now: Instant) -> bool {
        let before = self.kind6_at(now);
        self.enclave_kind6 = capable;
        self.enclave_kind6_at = Some(now);
        before != self.kind6_at(now)
    }

    /// A member's kind-6 capability claim (gossip); one from outside the members is ignored.
    pub fn record_member_caps_kind6(
        &mut self,
        author: libp2p::PeerId,
        capable: bool,
        now: Instant,
    ) -> bool {
        self.peers.record_kind6(author, capable, now)
    }

    /// What this node gossips to the members: its enclave's capability, if read recently.
    pub fn own_claim(&self, now: Instant) -> bool {
        self.enclave_kind5
            && self
                .enclave_kind5_at
                .is_some_and(|t| now.saturating_duration_since(t) <= CAPS_MAX_AGE)
    }

    /// Record what this node's enclave reported; returns whether [`Self::kind5`] changed.
    pub fn set_enclave_kind5(&mut self, capable: bool) -> bool {
        self.set_enclave_kind5_at(capable, Instant::now())
    }

    pub fn set_enclave_kind5_at(&mut self, capable: bool, now: Instant) -> bool {
        let before = self.kind5_at(now);
        self.enclave_kind5 = capable;
        self.enclave_kind5_at = Some(now);
        before != self.kind5_at(now)
    }

    /// The other members, whose capability claims kind 5 waits for.
    pub fn set_members(&mut self, members: Vec<libp2p::PeerId>) {
        self.peers.set_members(members);
    }

    /// Whether every other member is verified capable at `now` ([`MemberCaps::all_capable`]).
    pub fn members_verified(&self, now: Instant) -> std::result::Result<(), String> {
        self.peers.all_capable(now)
    }

    /// Whether every other member is verified kind-6 capable at `now`.
    #[cfg(test)]
    pub fn members_verified_kind6(&self, now: Instant) -> std::result::Result<(), String> {
        self.peers.all_capable_kind6(now)
    }

    /// A member's capability claim (gossip); one from outside the members is ignored.
    pub fn record_member_caps(
        &mut self,
        author: libp2p::PeerId,
        capable: bool,
        now: Instant,
    ) -> bool {
        self.peers.record(author, capable, now)
    }

    pub fn offer(&mut self, sequence: u32, kind: u8, blob: Vec<u8>, now: Instant) -> SettleOffered {
        if kind == WD_ROLLBACK_FAILED && !self.kind5_at(now) {
            tracing::warn!(
                sequence,
                why = self.kind5_blocker(now).unwrap_or_default(),
                "log withdrawals: a kind-5 (R-f) settle is not pooled: kind 5 is off"
            );
            return SettleOffered::Gated;
        }
        if kind == WD_ROLLBACK_FAILED_HISTORICAL && !self.kind6_at(now) {
            tracing::warn!(
                sequence,
                why = self.kind6_blocker(now).unwrap_or_default(),
                "log withdrawals: a kind-6 (R-f historical) settle is not pooled: kind 6 is off"
            );
            return SettleOffered::Gated;
        }
        if self.backoff.get(&sequence).is_some_and(|t| now < *t) {
            return SettleOffered::BackingOff;
        }
        self.backoff.remove(&sequence);
        if let Some(i) = self.items.get_mut(&sequence) {
            // a pooled R-a or R-f (flipped by the enclave's own answer) is not undone by the sweep's
            // finalize; the sweep's R-f (it read a tec result) does replace a pooled finalize. The
            // historical pair the same: a pooled kind 6 is not undone by the sweep's kind 2
            let keep = (matches!(i.kind, WD_ROLLBACK_STOLEN | WD_ROLLBACK_FAILED)
                && kind == WD_FINALIZE)
                || (i.kind == WD_ROLLBACK_FAILED_HISTORICAL && kind == WD_FINALIZE_HISTORICAL);
            if !keep {
                i.kind = kind;
            }
            i.blob = blob;
            return SettleOffered::Replaced;
        }
        if self.items.len() >= MAX_POOLED {
            return SettleOffered::Full;
        }
        self.items.insert(
            sequence,
            SettleItem {
                kind,
                blob,
                retry_at: None,
            },
        );
        SettleOffered::New
    }

    /// The sweep read the enclave's rows: a proof for a row that is gone is not needed any more.
    pub fn retain_rows(&mut self, rows: &[u32]) {
        let keep = |s: &u32| rows.contains(s) || self.trigger == Some(*s);
        self.items.retain(|s, _| keep(s));
        self.backoff.retain(|s, _| keep(s));
        self.historical.retain(|s| rows.contains(s));
    }

    /// Whether a new high-water trigger may be proposed now: none in flight, and the rate limit passed.
    pub fn trigger_ready(&self, now: Instant) -> bool {
        self.trigger.is_none() && self.trigger_next.is_none_or(|t| now >= t)
    }

    /// Pool the trigger's R-b (kind 4) at the escrow Sequence `p` it proves.
    pub fn offer_trigger(&mut self, p: u32, blob: Vec<u8>, now: Instant) -> SettleOffered {
        if !self.trigger_ready(now) {
            return SettleOffered::BackingOff;
        }
        let o = self.offer(p, WD_ROLLBACK_EXPIRED, blob, now);
        if matches!(o, SettleOffered::New | SettleOffered::Replaced) {
            self.trigger = Some(p);
            self.trigger_next = Some(now + TRIGGER_EVERY);
        }
        o
    }

    /// Whether the landed Payment at S must be proven by the historical kind (its ledger is below the
    /// log's pin, so the ordinary finalize is refused -3077).
    pub fn wants_historical(&self, sequence: u32) -> bool {
        self.historical.contains(&sequence)
    }

    pub fn has_ready(&self, now: Instant) -> bool {
        self.items
            .values()
            .any(|i| i.retry_at.is_none_or(|t| now >= t))
    }

    pub fn for_batch(&self, now: Instant, max: usize) -> Vec<SettleLead> {
        // a kind-5 proof pooled while kind 5 was on stays pooled, but goes into a batch only while it
        // is still on: a member may have turned unknown or incapable since
        let kind5 = self.kind5_at(now);
        let kind6 = self.kind6_at(now);
        self.items
            .iter()
            .filter(|(_, i)| i.retry_at.is_none_or(|t| now >= t))
            .filter(|(_, i)| i.kind != WD_ROLLBACK_FAILED || kind5)
            .filter(|(_, i)| i.kind != WD_ROLLBACK_FAILED_HISTORICAL || kind6)
            .filter_map(|(s, i)| {
                let entry = crate::log_entry::encode_wd_settle(i.kind, &i.blob).ok()?;
                Some(SettleLead {
                    sequence: *s,
                    kind: i.kind,
                    entry,
                    blob: i.blob.clone(),
                })
            })
            .take(max)
            .collect()
    }

    /// The enclave answered the `kind` proof for S at `add`.
    pub fn answer(
        &mut self,
        sequence: u32,
        kind: u8,
        answer: Result<(), i64>,
        now: Instant,
    ) -> SettleVerdict {
        let kind5 = self.kind5_at(now);
        let kind6 = self.kind6_at(now);
        let v = settle_verdict_gated(kind, answer, kind5, kind6);
        if !kind5 && kind == WD_FINALIZE && answer == Err(rc::TX_FAILED) {
            tracing::warn!(
                sequence,
                "log withdrawals: the Payment at S was included and failed (tec); kind 5 (R-f) is off \
                 on this node (--log-wd-kind5), so the row is not rolled back by the log: it backs off \
                 and needs an operator, as before R-f"
            );
        }
        if kind5 && !kind6 && kind == WD_FINALIZE_HISTORICAL && answer == Err(rc::TX_FAILED) {
            tracing::warn!(
                sequence,
                why = self.kind6_blocker(now).unwrap_or_default(),
                "log withdrawals: the Payment at S was included and failed (tec), proven historically; \
                 R-f historical (kind 6) is not enabled cluster-wide, so the row stays pending and the \
                 sweep offers kind 6 once it is"
            );
        }
        match v {
            SettleVerdict::Carried | SettleVerdict::Gone => {
                self.items.remove(&sequence);
                self.historical.remove(&sequence);
            }
            SettleVerdict::Retry => {
                if let Some(i) = self.items.get_mut(&sequence) {
                    i.retry_at = Some(now + RETRY_AFTER);
                }
            }
            SettleVerdict::Flip(k) => {
                if let Some(i) = self.items.get_mut(&sequence) {
                    i.kind = k;
                    i.retry_at = None;
                }
            }
            SettleVerdict::NeedsHistorical => {
                self.items.remove(&sequence);
                self.historical.insert(sequence);
            }
            SettleVerdict::Dropped => {
                self.items.remove(&sequence);
                self.backoff.insert(sequence, now + DROP_BACKOFF);
            }
        }
        if self.trigger == Some(sequence) && !self.items.contains_key(&sequence) {
            self.trigger = None;
        }
        v
    }

    #[cfg(test)]
    pub fn kind_of(&self, sequence: u32) -> Option<u8> {
        self.items.get(&sequence).map(|i| i.kind)
    }
}

pub type SharedSettlePool = Arc<std::sync::Mutex<SettlePool>>;

#[cfg(test)]
mod tests {
    use super::*;

    const ESCROW: &str = "rsYxPK8SyEeozagj6CiLKAdi1NAi1Y2Bh7";
    const DEST: &str = "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe";

    fn req(amount: &str, max_ledger: u32) -> WithdrawRequest {
        serde_json::from_value(serde_json::json!({
            "user_id": DEST,
            "amount": amount,
            "destination": DEST,
            "destination_tag": 7,
            "user_pubkey": format!("02{}", "ab".repeat(32)),
            "user_sig": "30".repeat(70),
            "auth_nonce": "3",
            "max_ledger": max_ledger,
        }))
        .unwrap()
    }

    fn dr(exists: bool, flags: u32, auth: bool) -> DestRead {
        DestRead {
            exists,
            flags,
            reserve_base_drops: 1_000_000,
            escrow_authorized: auth,
        }
    }

    #[test]
    fn a_payment_that_would_be_included_but_fail_is_refused_before_the_reserve() {
        // tecNO_DST_INSUF_XRP: a new account needs at least the base reserve
        assert!(dest_refusal(&dr(false, 0, true), false, 999_999).is_some());
        assert!(
            dest_refusal(&dr(false, 0, true), false, 1_000_000).is_none(),
            "exactly the reserve creates it"
        );
        // tecDST_TAG_NEEDED
        let tagged = dr(true, LSF_REQUIRE_DEST_TAG, true);
        assert!(dest_refusal(&tagged, false, 5).is_some());
        assert!(
            dest_refusal(&tagged, true, 5).is_none(),
            "a tag satisfies RequireDest"
        );
        // tecNO_PERMISSION: DepositAuth without a preauth for the escrow
        assert!(dest_refusal(&dr(true, LSF_DEPOSIT_AUTH, false), true, 5).is_some());
        assert!(
            dest_refusal(&dr(true, LSF_DEPOSIT_AUTH, true), true, 5).is_none(),
            "preauthorised"
        );
        // an ordinary existing account, any amount
        assert!(dest_refusal(&dr(true, 0, true), false, 1).is_none());
        // the reserve rule is for a NEW account only
        assert!(dest_refusal(&dr(true, 0, true), false, 10).is_none());
    }

    #[test]
    fn the_sequence_clears_every_reserved_slot() {
        assert_eq!(next_sequence(100, 0), Some(100), "nothing reserved");
        assert_eq!(next_sequence(100, 99), Some(100), "all landed");
        assert_eq!(
            next_sequence(100, 100),
            Some(101),
            "S=100 in flight: the next one takes 101, not a collision at 100"
        );
        assert_eq!(next_sequence(100, 104), Some(105));
        assert_eq!(
            next_sequence(1, u32::MAX),
            None,
            "no slot above the high-water"
        );
    }

    #[test]
    fn l_is_bounded_by_the_users_deadline_and_must_leave_room_to_land() {
        assert_eq!(last_ledger(1000, 5000), Ok(1040));
        assert_eq!(
            last_ledger(1000, 1010),
            Ok(1010),
            "the user's max_ledger caps it"
        );
        assert_eq!(
            last_ledger(1000, 1002),
            Ok(1002),
            "two ledgers is the least"
        );
        assert!(last_ledger(1000, 1001).is_err());
        assert!(
            last_ledger(u64::from(u32::MAX), u32::MAX).is_err(),
            "no overflow"
        );
    }

    #[test]
    fn a_request_becomes_the_e5_entry_naming_its_blob() {
        let p = prepare(&req("5", 5000), ESCROW, 2, 100, 100, 1000).unwrap();
        assert_eq!(p.sequence, 101);
        assert_eq!(p.last_ledger, 1040);
        assert_eq!(p.amount_fp8, 500_000_000);
        assert_eq!(p.entry, crate::log_entry::encode_wd_reserve(&p.blob));
        assert_eq!(p.tx_json["Sequence"], 101);
        assert_eq!(p.tx_json["Amount"], "5000000");
        assert_eq!(p.tx_json["Fee"], "36");
        assert_eq!(p.tx_json["DestinationTag"], 7);
        // the blob carries exactly the bytes the co-signers will sign
        let tx = crate::withdrawal::for_signing_blob(&p.tx_json).unwrap();
        let tl = u16::from_be_bytes([p.blob[0], p.blob[1]]) as usize;
        assert_eq!(&p.blob[2..2 + tl], &tx[..]);
        let tail = &p.blob[p.blob.len() - 12..];
        assert_eq!(&tail[..8], &3u64.to_be_bytes(), "nonce");
        assert_eq!(&tail[8..], &5000u32.to_be_bytes(), "max_ledger");
    }

    #[test]
    fn a_request_that_cannot_be_reserved_is_refused_before_the_log() {
        assert!(
            prepare(&req("0", 5000), ESCROW, 2, 1, 0, 1000).is_err(),
            "zero"
        );
        assert!(
            prepare(&req("0.0000001", 5000), ESCROW, 2, 1, 0, 1000).is_err(),
            "sub-drop"
        );
        assert!(
            prepare(&req("5", 1001), ESCROW, 2, 1, 0, 1000).is_err(),
            "deadline"
        );
        let mut r = req("5", 5000);
        r.destination = "nope".into();
        assert!(prepare(&r, ESCROW, 2, 1, 0, 1000).is_err(), "destination");
        let mut r = req("5", 5000);
        r.auth = None;
        assert!(
            prepare(&r, ESCROW, 2, 1, 0, 1000).is_err(),
            "no authorisation"
        );
        let mut r = req("5", 5000);
        r.user_id = "r".repeat(36);
        assert!(
            prepare(&r, ESCROW, 2, 1, 0, 1000).is_err(),
            "user id the log cannot carry"
        );
    }

    #[tokio::test]
    async fn the_payout_retries_until_it_submits_or_l_passes() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let n = AtomicU32::new(0);
        let ok = payout_loop(
            || async {
                if n.fetch_add(1, Ordering::SeqCst) < 2 {
                    anyhow::bail!("a member has not applied the reserve yet")
                }
                Ok("H".to_string())
            },
            || async { false },
            Duration::from_millis(1),
            7,
        )
        .await;
        assert!(ok);
        assert_eq!(n.load(Ordering::SeqCst), 3, "two refusals, then submitted");
        let m = AtomicU32::new(0);
        let ok = payout_loop(
            || async {
                m.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("refused")
            },
            || async { true },
            Duration::from_millis(1),
            7,
        )
        .await;
        assert!(!ok, "past L: stops, E6 R-b refunds");
        assert_eq!(m.load(Ordering::SeqCst), 1);
    }

    // ── the settle pool ──

    #[test]
    fn settle_codes_map_to_the_right_next_step() {
        use SettleVerdict::*;
        assert_eq!(settle_verdict(1, Ok(())), Carried);
        assert_eq!(settle_verdict(1, Err(rc::NO_ROW)), Gone);
        assert_eq!(settle_verdict(1, Err(-3069)), Flip(WD_ROLLBACK_STOLEN));
        assert_eq!(settle_verdict(3, Err(-3072)), Flip(WD_FINALIZE));
        assert_eq!(settle_verdict(1, Err(-3077)), NeedsHistorical);
        assert_eq!(settle_verdict(4, Err(-3077)), Retry);
        for c in [-3015, -3071, -3074, -3081, -3087, -3208, -3212, -74, -17] {
            assert_eq!(settle_verdict(1, Err(c)), Retry, "code {c}");
        }
        // a historical proof showing a different tx cannot become R-a (that needs the old ledger's
        // own validations): for an operator
        assert_eq!(settle_verdict(2, Err(-3069)), Dropped);
        for c in [-3073, -3207, -3213, -3001, -63] {
            assert_eq!(settle_verdict(1, Err(c)), Dropped, "code {c}");
        }
    }

    #[test]
    fn a_settle_proof_goes_out_once_per_slot_and_leaves_when_carried() {
        let now = Instant::now();
        let mut p = SettlePool::default();
        assert_eq!(p.offer(12, WD_FINALIZE, vec![2], now), SettleOffered::New);
        assert_eq!(
            p.offer(10, WD_ROLLBACK_EXPIRED, vec![1], now),
            SettleOffered::New
        );
        assert_eq!(
            p.offer(12, WD_FINALIZE, vec![3], now),
            SettleOffered::Replaced
        );
        let b = p.for_batch(now, 16);
        assert_eq!(b.len(), 2);
        assert_eq!(
            (b[0].sequence, b[0].kind),
            (10, WD_ROLLBACK_EXPIRED),
            "lowest S first"
        );
        assert_eq!(b[1].blob, vec![3], "the fresher proof");
        assert_eq!(
            b[1].entry,
            crate::log_entry::encode_wd_settle(1, &[3]).unwrap()
        );
        assert_eq!(p.for_batch(now, 1).len(), 1, "the cap");
        assert_eq!(
            p.answer(10, WD_ROLLBACK_EXPIRED, Ok(()), now),
            SettleVerdict::Carried
        );
        assert_eq!(
            p.answer(12, WD_FINALIZE, Err(rc::NO_ROW), now),
            SettleVerdict::Gone
        );
        assert!(p.for_batch(now, 16).is_empty());
    }

    #[test]
    fn a_finalize_on_a_different_tx_becomes_r_a_at_once_and_the_sweep_does_not_undo_it() {
        let now = Instant::now();
        let mut p = SettlePool::default();
        p.offer(5, WD_FINALIZE, vec![9], now);
        assert_eq!(
            p.answer(5, WD_FINALIZE, Err(rc::DIFFERENT_CONTENT), now),
            SettleVerdict::Flip(WD_ROLLBACK_STOLEN)
        );
        assert_eq!(p.kind_of(5), Some(WD_ROLLBACK_STOLEN));
        assert!(p.has_ready(now), "no wait");
        p.offer(5, WD_FINALIZE, vec![9], now);
        assert_eq!(p.kind_of(5), Some(WD_ROLLBACK_STOLEN));
        assert_eq!(p.for_batch(now, 16)[0].entry[5], WD_ROLLBACK_STOLEN);
    }

    #[test]
    fn failed_landing_codes_map_to_the_right_next_step() {
        use SettleVerdict::*;
        // finalize on a tx whose result is not tes: the same proof, as R-f
        assert_eq!(
            settle_verdict(WD_FINALIZE, Err(rc::TX_FAILED)),
            Flip(WD_ROLLBACK_FAILED)
        );
        // R-f on a tx that succeeded: the same proof, as finalize
        assert_eq!(
            settle_verdict(WD_ROLLBACK_FAILED, Err(rc::RF_ON_LANDED)),
            Flip(WD_FINALIZE)
        );
        // R-f never becomes R-a (R-a is tes-only), and a result outside tec is for an operator
        assert_eq!(
            settle_verdict(WD_ROLLBACK_FAILED, Err(rc::DIFFERENT_CONTENT)),
            Dropped
        );
        assert_eq!(
            settle_verdict(WD_ROLLBACK_FAILED, Err(rc::RF_NOT_TEC)),
            Dropped
        );
        // R-f below the pin asks for its historical form (kind 6), never for kind 2
        assert_eq!(
            settle_verdict(WD_ROLLBACK_FAILED, Err(rc::BELOW_PIN)),
            NeedsHistorical
        );
        // finalize and historical finalize flip on TX_FAILED (to 5 and 6); R-a does not
        assert_eq!(
            settle_verdict(WD_ROLLBACK_STOLEN, Err(rc::TX_FAILED)),
            Dropped
        );
        assert_eq!(settle_verdict(WD_ROLLBACK_FAILED, Ok(())), Carried);
        assert_eq!(settle_verdict(WD_ROLLBACK_FAILED, Err(rc::NO_ROW)), Gone);
        for c in [-3015, -3071, -3081, -3087, -3208, -3212, -74, -17] {
            assert_eq!(
                settle_verdict(WD_ROLLBACK_FAILED, Err(c)),
                Retry,
                "code {c}"
            );
        }
    }

    /// Two other members, both reporting a capable enclave at `now`.
    fn members_capable(p: &mut SettlePool, now: Instant) -> [libp2p::PeerId; 2] {
        let m = [libp2p::PeerId::random(), libp2p::PeerId::random()];
        p.set_members(m.to_vec());
        for x in m {
            assert!(p.record_member_caps(x, true, now));
        }
        m
    }

    /// The cross-member gate: kind 5 is offered only when the flag is on, this node's enclave
    /// reported the capability recently, and EVERY other member reported a capable enclave within
    /// CAPS_MAX_AGE. An unknown, incapable or stale member, an unknown member set, or a stale own
    /// read each turn it off; a claim from outside the members does not count.
    #[test]
    fn kind5_is_offered_only_when_every_member_is_verified_capable() {
        let t0 = Instant::now();
        let on = |p: &SettlePool, t: Instant| p.kind5_at(t);
        let mut p = SettlePool::new(true);
        p.set_enclave_kind5_at(true, t0);
        assert!(!on(&p, t0), "no member set known");
        assert!(p.kind5_blocker(t0).unwrap().contains("member set"));
        let [a, b] = [libp2p::PeerId::random(), libp2p::PeerId::random()];
        p.set_members(vec![a, b]);
        assert!(!on(&p, t0), "no member has reported");
        p.record_member_caps(a, true, t0);
        assert!(!on(&p, t0), "b unknown");
        assert!(p.kind5_blocker(t0).unwrap().contains("has not reported"));
        // b runs an enclave without R-f (one that still emits the 194-byte head report)
        p.record_member_caps(b, false, t0);
        assert!(!on(&p, t0), "b incapable");
        assert!(p
            .kind5_blocker(t0)
            .unwrap()
            .contains("cannot settle kind 5"));
        // a non-member's claim is not taken and does not stand in for b
        assert!(!p.record_member_caps(libp2p::PeerId::random(), true, t0));
        assert!(!on(&p, t0));
        // all three capable: on
        p.record_member_caps(b, true, t0);
        assert!(on(&p, t0), "{:?}", p.kind5_blocker(t0));
        assert!(on(&p, t0 + CAPS_MAX_AGE));
        // a stale member report: off
        let late = t0 + CAPS_MAX_AGE + Duration::from_secs(1);
        p.set_enclave_kind5_at(true, late);
        p.record_member_caps(a, true, late);
        assert!(!on(&p, late), "b's report is stale");
        assert!(p.kind5_blocker(late).unwrap().contains("old"));
        p.record_member_caps(b, true, late);
        assert!(on(&p, late));
        // this node's own read gone stale: off, and it claims nothing to the members
        let later = late + CAPS_MAX_AGE + Duration::from_secs(1);
        p.record_member_caps(a, true, later);
        p.record_member_caps(b, true, later);
        assert!(!on(&p, later), "own read stale");
        assert!(!p.own_claim(later));
        assert!(p.own_claim(late));
        // the flag off: off whatever the members say
        let mut q = SettlePool::new(false);
        q.set_members(vec![a, b]);
        q.set_enclave_kind5_at(true, t0);
        q.record_member_caps(a, true, t0);
        q.record_member_caps(b, true, t0);
        assert!(!q.kind5_at(t0));
    }

    /// A kind-5 proof pooled while every member was capable is not put in a batch once one is not.
    #[test]
    fn a_pooled_kind5_waits_while_a_member_is_not_verified() {
        let t0 = Instant::now();
        let mut p = SettlePool::new(true);
        p.set_enclave_kind5_at(true, t0);
        let [a, b] = members_capable(&mut p, t0);
        assert_eq!(
            p.offer(7, WD_ROLLBACK_FAILED, vec![5], t0),
            SettleOffered::New
        );
        p.offer(8, WD_FINALIZE, vec![6], t0);
        let kinds = |p: &SettlePool, t| {
            p.for_batch(t, 16)
                .iter()
                .map(|l| l.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(kinds(&p, t0), vec![WD_ROLLBACK_FAILED, WD_FINALIZE]);
        p.record_member_caps(b, false, t0);
        assert_eq!(kinds(&p, t0), vec![WD_FINALIZE], "b incapable");
        p.record_member_caps(b, true, t0);
        let stale = t0 + CAPS_MAX_AGE + Duration::from_secs(1);
        p.set_enclave_kind5_at(true, stale);
        p.record_member_caps(a, true, stale);
        assert_eq!(kinds(&p, stale), vec![WD_FINALIZE], "b stale");
        p.record_member_caps(b, true, stale);
        assert_eq!(kinds(&p, stale), vec![WD_ROLLBACK_FAILED, WD_FINALIZE]);
        // and a tec-failed finalize is not flipped to R-f while a member is not verified
        p.record_member_caps(b, false, stale);
        p.offer(9, WD_FINALIZE, vec![7], stale);
        assert_eq!(
            p.answer(9, WD_FINALIZE, Err(rc::TX_FAILED), stale),
            SettleVerdict::Dropped
        );
    }

    /// Kind 5 needs the flag AND the enclave capability: the flag alone (an orch ahead of its enclave)
    /// or the capability alone (an enclave ahead of the operator) leaves R-f out of the pool.
    #[test]
    fn kind5_needs_the_flag_and_the_enclave_capability() {
        let now = Instant::now();
        for (flag, cap, on) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, true),
        ] {
            assert_eq!(kind5_enabled(flag, cap), on, "flag {flag} cap {cap}");
            let mut p = SettlePool::new(flag);
            members_capable(&mut p, now);
            assert!(!p.kind5(), "no capability is read yet: off");
            assert_eq!(p.set_enclave_kind5(cap), on, "the change is reported");
            assert_eq!(p.kind5(), on);
            let offered = p.offer(7, WD_ROLLBACK_FAILED, vec![5], now);
            assert_eq!(
                matches!(offered, SettleOffered::Gated),
                !on,
                "flag {flag} cap {cap}: {offered:?}"
            );
        }
        // an enclave swapped back to one without the capability turns it off again
        let mut p = SettlePool::new(true);
        members_capable(&mut p, now);
        p.set_enclave_kind5(true);
        assert!(p.set_enclave_kind5(false));
        assert!(!p.kind5());
    }

    /// B6: kind 5 is off unless configured; off, nothing turns into kind 5 and the tec-failed row takes
    /// the pre-R-f path (the finalize refused for good, a back-off, an operator).
    #[test]
    fn with_kind5_off_no_r_f_is_pooled_flipped_or_carried() {
        use SettleVerdict::*;
        assert!(!SettlePool::default().kind5(), "off by default");
        assert_eq!(
            settle_verdict_gated(WD_FINALIZE, Err(rc::TX_FAILED), false, false),
            Dropped
        );
        assert_eq!(
            settle_verdict_gated(WD_FINALIZE, Err(rc::TX_FAILED), true, false),
            Flip(WD_ROLLBACK_FAILED)
        );
        // every other answer is the ungated one, in both modes
        for k5 in [false, true] {
            assert_eq!(
                settle_verdict_gated(WD_FINALIZE, Err(rc::DIFFERENT_CONTENT), k5, false),
                Flip(WD_ROLLBACK_STOLEN)
            );
            assert_eq!(
                settle_verdict_gated(WD_FINALIZE, Ok(()), k5, false),
                Carried
            );
        }
        let now = Instant::now();
        let mut p = SettlePool::default();
        assert_eq!(
            p.offer(5, WD_ROLLBACK_FAILED, vec![2], now),
            SettleOffered::Gated
        );
        assert!(p.for_batch(now, 16).is_empty(), "nothing pooled");
        p.offer(5, WD_FINALIZE, vec![9], now);
        assert_eq!(
            p.answer(5, WD_FINALIZE, Err(rc::TX_FAILED), now),
            Dropped,
            "the pre-R-f answer"
        );
        assert!(p.for_batch(now, 16).is_empty(), "the row backs off");
        assert_eq!(
            p.offer(5, WD_FINALIZE, vec![9], now),
            SettleOffered::BackingOff
        );
        assert!(p
            .for_batch(now + DROP_BACKOFF, 16)
            .iter()
            .all(|l| l.kind != WD_ROLLBACK_FAILED));
    }

    #[test]
    fn a_finalize_on_a_failed_tx_becomes_r_f_and_the_sweep_does_not_undo_it() {
        let now = Instant::now();
        let mut p = SettlePool::new(true);
        members_capable(&mut p, now);
        p.set_enclave_kind5(true);
        p.offer(5, WD_FINALIZE, vec![9], now);
        assert_eq!(
            p.answer(5, WD_FINALIZE, Err(rc::TX_FAILED), now),
            SettleVerdict::Flip(WD_ROLLBACK_FAILED)
        );
        assert_eq!(p.kind_of(5), Some(WD_ROLLBACK_FAILED));
        assert!(p.has_ready(now), "no wait");
        p.offer(5, WD_FINALIZE, vec![9], now);
        assert_eq!(
            p.kind_of(5),
            Some(WD_ROLLBACK_FAILED),
            "the sweep's finalize keeps R-f"
        );
        assert_eq!(p.for_batch(now, 16)[0].entry[5], WD_ROLLBACK_FAILED);
        // and the enclave's own answer turns it back: R-f on a tx that succeeded is a finalize
        assert_eq!(
            p.answer(5, WD_ROLLBACK_FAILED, Err(rc::RF_ON_LANDED), now),
            SettleVerdict::Flip(WD_FINALIZE)
        );
        assert_eq!(p.kind_of(5), Some(WD_FINALIZE));
    }

    #[test]
    fn the_sweeps_r_f_replaces_a_pooled_finalize() {
        let now = Instant::now();
        let mut p = SettlePool::new(true);
        members_capable(&mut p, now);
        p.set_enclave_kind5(true);
        p.offer(5, WD_FINALIZE, vec![1], now);
        assert_eq!(
            p.offer(5, WD_ROLLBACK_FAILED, vec![2], now),
            SettleOffered::Replaced
        );
        let b = p.for_batch(now, 16);
        assert_eq!(
            (b[0].kind, b[0].blob.clone()),
            (WD_ROLLBACK_FAILED, vec![2])
        );
        assert_eq!(
            b[0].entry,
            crate::log_entry::encode_wd_settle(WD_ROLLBACK_FAILED, &[2]).unwrap()
        );
    }

    #[test]
    fn a_settle_refused_for_now_waits_and_is_tried_again() {
        let now = Instant::now();
        let mut p = SettlePool::default();
        p.offer(5, WD_ROLLBACK_EXPIRED, vec![1], now);
        assert_eq!(
            p.answer(5, WD_ROLLBACK_EXPIRED, Err(rc::RB_NOT_PAST_L), now),
            SettleVerdict::Retry
        );
        assert!(!p.has_ready(now));
        assert!(p.for_batch(now, 16).is_empty(), "waits");
        // the sweep re-offers a fresh proof meanwhile: it keeps the wait
        assert_eq!(
            p.offer(5, WD_ROLLBACK_EXPIRED, vec![2], now),
            SettleOffered::Replaced
        );
        assert!(!p.has_ready(now));
        let later = now + RETRY_AFTER;
        assert_eq!(
            p.for_batch(later, 16)[0].blob,
            vec![2],
            "tried again, the fresh proof"
        );
    }

    #[test]
    fn a_settle_refused_for_good_backs_off_and_is_offered_again_later() {
        let now = Instant::now();
        let mut p = SettlePool::default();
        p.offer(5, WD_FINALIZE, vec![1], now);
        assert_eq!(
            p.answer(5, WD_FINALIZE, Err(-3073), now),
            SettleVerdict::Dropped
        );
        assert_eq!(
            p.offer(5, WD_FINALIZE, vec![1], now),
            SettleOffered::BackingOff
        );
        assert!(p.for_batch(now, 16).is_empty());
        assert_eq!(
            p.offer(5, WD_FINALIZE, vec![1], now + DROP_BACKOFF),
            SettleOffered::New,
            "never dropped for good: the sweep's next proof goes in"
        );
    }

    #[test]
    fn a_landed_payment_below_the_pin_asks_for_the_historical_proof() {
        let now = Instant::now();
        let mut p = SettlePool::default();
        p.offer(5, WD_FINALIZE, vec![1], now);
        assert_eq!(
            p.answer(5, WD_FINALIZE, Err(rc::BELOW_PIN), now),
            SettleVerdict::NeedsHistorical
        );
        assert!(p.wants_historical(5));
        assert_eq!(
            p.offer(5, WD_FINALIZE_HISTORICAL, vec![2], now),
            SettleOffered::New
        );
        assert_eq!(
            p.answer(5, WD_FINALIZE_HISTORICAL, Ok(()), now),
            SettleVerdict::Carried
        );
        assert!(!p.wants_historical(5));
    }

    #[test]
    fn rows_the_enclave_no_longer_holds_leave_the_pool() {
        let now = Instant::now();
        let mut p = SettlePool::default();
        p.offer(5, WD_FINALIZE, vec![1], now);
        p.offer(6, WD_FINALIZE, vec![1], now);
        p.retain_rows(&[6]);
        let b = p.for_batch(now, 16);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].sequence, 6);
    }

    #[test]
    fn the_pool_is_bounded() {
        let now = Instant::now();
        let mut p = SettlePool::default();
        for s in 0..MAX_POOLED as u32 {
            assert_eq!(p.offer(s, WD_FINALIZE, vec![1], now), SettleOffered::New);
        }
        assert_eq!(
            p.offer(u32::MAX, WD_FINALIZE, vec![1], now),
            SettleOffered::Full
        );
    }

    /// Kind 6 is R-f proven historically: the enclave's answers move between kind 2 and kind 6
    /// exactly as they move between kind 1 and kind 5.
    #[test]
    fn historical_failed_landing_codes_map_to_the_right_next_step() {
        use SettleVerdict::*;
        let k6 = WD_ROLLBACK_FAILED_HISTORICAL;
        // a historical finalize on a tx that failed: the same XHWF bundle, as kind 6
        assert_eq!(
            settle_verdict(WD_FINALIZE_HISTORICAL, Err(rc::TX_FAILED)),
            Flip(k6)
        );
        // kind 6 on a tx that succeeded: the same bundle, as a historical finalize
        assert_eq!(
            settle_verdict(k6, Err(rc::RF_ON_LANDED)),
            Flip(WD_FINALIZE_HISTORICAL)
        );
        // RF_ON_LANDED on kind 6 never goes to kind 1 (the bundle is XHWF), and kind 5's flips are
        // not kind 6's
        assert_ne!(settle_verdict(k6, Err(rc::RF_ON_LANDED)), Flip(WD_FINALIZE));
        assert_eq!(
            settle_verdict(WD_FINALIZE, Err(rc::TX_FAILED)),
            Flip(WD_ROLLBACK_FAILED)
        );
        // a different tx, or a result outside tec: for an operator, as kind 5
        assert_eq!(settle_verdict(k6, Err(rc::DIFFERENT_CONTENT)), Dropped);
        assert_eq!(settle_verdict(k6, Err(rc::RF_NOT_TEC)), Dropped);
        assert_eq!(settle_verdict(k6, Ok(())), Carried);
        assert_eq!(settle_verdict(k6, Err(rc::NO_ROW)), Gone);
        // the codes kind 2 gives for quorum / chain / window: the same verdicts
        for c in [-3015, -3071, -3081, -3087, -3208, -3212, -74, -17] {
            assert_eq!(settle_verdict(k6, Err(c)), Retry, "code {c}");
            assert_eq!(
                settle_verdict(k6, Err(c)),
                settle_verdict(WD_FINALIZE_HISTORICAL, Err(c)),
                "code {c}"
            );
        }
        assert_eq!(
            settle_verdict(k6, Err(rc::BELOW_PIN)),
            settle_verdict(WD_FINALIZE_HISTORICAL, Err(rc::BELOW_PIN)),
        );
    }

    /// The gate on the flips: a flip to kind 6 while kind 6 is off is held (the row stays pending and
    /// the sweep is asked for the historical form), never dropped; with the flag off it is the
    /// pre-kind-6 drop. Kind 5's gating is unchanged.
    #[test]
    fn a_flip_to_kind6_is_held_while_kind6_is_off() {
        use SettleVerdict::*;
        let k6 = WD_ROLLBACK_FAILED_HISTORICAL;
        let tec2 =
            |k5, k6on| settle_verdict_gated(WD_FINALIZE_HISTORICAL, Err(rc::TX_FAILED), k5, k6on);
        assert_eq!(tec2(true, true), Flip(k6));
        assert_eq!(tec2(true, false), NeedsHistorical, "held, not dropped");
        assert_eq!(tec2(false, false), Dropped, "flag off: as before kind 6");
        // the flip back to kind 2 needs no gate
        for (k5, k6on) in [(false, false), (true, false), (true, true)] {
            assert_eq!(
                settle_verdict_gated(k6, Err(rc::RF_ON_LANDED), k5, k6on),
                Flip(WD_FINALIZE_HISTORICAL)
            );
            // kind 5's gate does not look at kind 6
            assert_eq!(
                settle_verdict_gated(WD_FINALIZE, Err(rc::TX_FAILED), k5, k6on),
                if k5 {
                    Flip(WD_ROLLBACK_FAILED)
                } else {
                    Dropped
                }
            );
        }
        // in the pool: the historical finalize is taken out, the row is marked for the historical
        // form, and it is NOT backing off: the sweep's next proof goes straight in
        let now = Instant::now();
        let mut p = SettlePool::new(true);
        members_capable(&mut p, now);
        p.set_enclave_kind5_at(true, now);
        assert!(p.kind5_at(now) && !p.kind6_at(now));
        p.offer(5, WD_FINALIZE_HISTORICAL, vec![1], now);
        assert_eq!(
            p.answer(5, WD_FINALIZE_HISTORICAL, Err(rc::TX_FAILED), now),
            NeedsHistorical
        );
        assert!(p.wants_historical(5));
        assert_eq!(p.kind_of(5), None);
        assert_eq!(
            p.offer(5, WD_FINALIZE_HISTORICAL, vec![1], now),
            SettleOffered::New,
            "not backing off"
        );
    }

    /// A kind-5 settle refused as below the pin asks the sweep for the historical form.
    #[test]
    fn a_failed_payment_below_the_pin_asks_for_the_historical_proof() {
        let now = Instant::now();
        let mut p = SettlePool::new(true);
        members_capable(&mut p, now);
        p.set_enclave_kind5_at(true, now);
        p.offer(5, WD_ROLLBACK_FAILED, vec![1], now);
        assert_eq!(
            p.answer(5, WD_ROLLBACK_FAILED, Err(rc::BELOW_PIN), now),
            SettleVerdict::NeedsHistorical
        );
        assert!(p.wants_historical(5));
        assert_eq!(p.kind_of(5), None);
    }

    /// Members with kind-5 and kind-6 claims as given, all at `now`.
    fn members_with(p: &mut SettlePool, now: Instant, k6: [bool; 2]) -> [libp2p::PeerId; 2] {
        let m = members_capable(p, now);
        for (x, c) in m.iter().zip(k6) {
            assert!(p.record_member_caps_kind6(*x, c, now));
        }
        m
    }

    /// The kind-6 gate: the kind-5 gate, AND this node's enclave reported kind 6 recently, AND every
    /// other member claimed kind 6 recently. Each missing piece turns it off; kind 5 is not affected.
    #[test]
    fn kind6_is_offered_only_when_kind5_is_and_every_member_is_kind6_capable() {
        let t0 = Instant::now();
        let full = |flag: bool| {
            let mut p = SettlePool::new(flag);
            p.set_enclave_kind5_at(true, t0);
            p.set_enclave_kind6_at(true, t0);
            let m = members_with(&mut p, t0, [true, true]);
            (p, m)
        };
        // all capable: on
        let (p, _) = full(true);
        assert!(p.kind6_at(t0), "{:?}", p.kind6_blocker(t0));
        // the flag off: off
        let (p, _) = full(false);
        assert!(!p.kind6_at(t0));
        assert!(p.kind6_blocker(t0).unwrap().contains("kind 5 is off"));
        // own enclave lacks kind 6: off, kind 5 still on
        let (mut p, _) = full(true);
        p.set_enclave_kind6_at(false, t0);
        assert!(!p.kind6_at(t0) && p.kind5_at(t0));
        assert!(p.kind6_blocker(t0).unwrap().contains("wd_settle_kind6"));
        assert!(!p.own_claim_kind6(t0));
        // own enclave lacks kind 5: off (kind 6 needs kind 5)
        let (mut p, _) = full(true);
        p.set_enclave_kind5_at(false, t0);
        assert!(!p.kind6_at(t0));
        // one member reports its enclave cannot settle kind 6: off
        let (mut p, [_, b]) = full(true);
        p.record_member_caps_kind6(b, false, t0);
        assert!(!p.kind6_at(t0) && p.kind5_at(t0));
        assert!(p
            .kind6_blocker(t0)
            .unwrap()
            .contains("cannot settle kind 6"));
        // an older member: its kind-5 claim arrives, it never sends a kind-6 one
        let mut p = SettlePool::new(true);
        p.set_enclave_kind5_at(true, t0);
        p.set_enclave_kind6_at(true, t0);
        let [a, _] = members_capable(&mut p, t0);
        p.record_member_caps_kind6(a, true, t0);
        assert!(p.kind5_at(t0), "kind 5 unaffected");
        assert!(!p.kind6_at(t0));
        assert!(p.kind6_blocker(t0).unwrap().contains("has not reported"));
        // a non-member's kind-6 claim is not taken
        assert!(!p.record_member_caps_kind6(libp2p::PeerId::random(), true, t0));
        // stale: a member's kind-6 claim ages out while its kind-5 one is fresh
        let (mut p, [a, b]) = full(true);
        let late = t0 + CAPS_MAX_AGE + Duration::from_secs(1);
        p.set_enclave_kind5_at(true, late);
        p.set_enclave_kind6_at(true, late);
        p.record_member_caps(a, true, late);
        p.record_member_caps(b, true, late);
        p.record_member_caps_kind6(a, true, late);
        assert!(p.kind5_at(late));
        assert!(!p.kind6_at(late), "b's kind-6 claim is stale");
        assert!(p.kind6_blocker(late).unwrap().contains("old"));
        p.record_member_caps_kind6(b, true, late);
        assert!(p.kind6_at(late));
        // this node's own kind-6 read gone stale: off, and it claims nothing
        let later = late + CAPS_MAX_AGE + Duration::from_secs(1);
        p.set_enclave_kind5_at(true, later);
        for x in [a, b] {
            p.record_member_caps(x, true, later);
            p.record_member_caps_kind6(x, true, later);
        }
        assert!(p.kind5_at(later));
        assert!(!p.kind6_at(later), "own kind-6 read stale");
        assert!(!p.own_claim_kind6(later));
    }

    /// A kind-6 proof is pooled and batched only while kind 6 is on; refused at the pool it is not
    /// put in back-off (nothing is dropped); a pooled kind 6 is not undone by the sweep's kind 2.
    #[test]
    fn kind6_is_pooled_and_batched_only_while_kind6_is_on() {
        let k6 = WD_ROLLBACK_FAILED_HISTORICAL;
        let t0 = Instant::now();
        let mut p = SettlePool::new(true);
        p.set_enclave_kind5_at(true, t0);
        p.set_enclave_kind6_at(true, t0);
        let [_, b] = members_with(&mut p, t0, [true, false]);
        assert_eq!(p.offer(7, k6, vec![5], t0), SettleOffered::Gated);
        assert!(p.for_batch(t0, 16).is_empty());
        assert_eq!(
            p.offer(7, WD_FINALIZE_HISTORICAL, vec![5], t0),
            SettleOffered::New,
            "not backing off"
        );
        p.record_member_caps_kind6(b, true, t0);
        assert_eq!(p.offer(7, k6, vec![6], t0), SettleOffered::Replaced);
        let lead = &p.for_batch(t0, 16)[0];
        assert_eq!((lead.kind, lead.blob.clone()), (k6, vec![6]));
        assert_eq!(
            lead.entry,
            crate::log_entry::encode_wd_settle(k6, &[6]).unwrap()
        );
        // the sweep's historical finalize does not undo the pooled kind 6
        p.offer(7, WD_FINALIZE_HISTORICAL, vec![7], t0);
        assert_eq!(p.kind_of(7), Some(k6));
        // a member turns incapable: the pooled kind 6 stays out of the batch
        p.record_member_caps_kind6(b, false, t0);
        assert!(p.for_batch(t0, 16).is_empty());
        // and a historical finalize the enclave answers as failed flips to kind 6 while it is on
        p.record_member_caps_kind6(b, true, t0);
        p.offer(8, WD_FINALIZE_HISTORICAL, vec![8], t0);
        assert_eq!(
            p.answer(8, WD_FINALIZE_HISTORICAL, Err(rc::TX_FAILED), t0),
            SettleVerdict::Flip(k6)
        );
        assert_eq!(p.kind_of(8), Some(k6));
        assert_eq!(
            p.answer(8, k6, Err(rc::RF_ON_LANDED), t0),
            SettleVerdict::Flip(WD_FINALIZE_HISTORICAL)
        );
        assert_eq!(p.kind_of(8), Some(WD_FINALIZE_HISTORICAL));
    }
}
