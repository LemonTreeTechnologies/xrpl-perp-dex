//! Operator roster — the authority that says WHO may request an admin operation.
//!
//! Authority model B (owner's decision 2026-10-09): admin operations are gated by a per-operator
//! roster, not the escrow key, and not the enclave node identities. This module is the
//! orchestrator-side loader + policy: it parses the roster, enforces the anti-rollback and
//! fail-closed invariants, and answers `can_op(address, op)`. The request SIGNATURE is still
//! checked by `auth::verify_operator_request`; what this changes is the ALLOWLIST that check is
//! made against — it becomes the roster's operators, replacing `signers_config.signers[]`.
//!
//! It gates the orchestrator's admin HTTP surface, NOT the enclave quorum that completes a
//! custody operation. The enclave still cosigns inside SGX. So the roster is the independent
//! authorization the admin surface lacked, in front of a gate that remains — defense in depth.
//!
//! TRUST ROOT (auditor ruling 2026-10-09, option 3): the roster file is operator-SIGNED,
//! Phoenix-style — `cluster_roster.vN.toml` + a detached SSHSIG, verified against a baked
//! `operator.pub`, with a monotonic `version` for anti-rollback. Changing the operator set
//! requires the operator key, NOT deploy/push access, so a pipeline compromise is not a custody-
//! authority compromise.
//!
//! The invariants mirror the enclave's trusted-MRENCLAVE allowlist
//! (`Enclave/trusted_mrenclaves.cpp`, the §33 rulings): fail-closed on empty/missing/bad-signature,
//! no replay/rollback (monotonic version), cluster binding, and a distinct error per cause.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;

/// A distinct reason per refusal, because "roster rejected" with no cause is how a surface comes
/// to look protected while it is not. Mirrors the enclave's `_ERR_` enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterError {
    /// No roster file where one was expected. Fail closed: the surface serves nothing.
    Missing(String),
    /// The file is not parseable as a roster.
    Malformed(String),
    /// Zero operators. An empty roster is "serve nothing", never "allow anyone".
    Empty,
    /// The roster is for a different cluster than this node runs (escrow mismatch).
    WrongCluster { file: String, running: String },
    /// A roster older than or equal to the one already in force — a rollback/replay attempt.
    Rollback { in_force: u64, offered: u64 },
    /// The detached signature has NOT been verified against the baked operator key. Returned
    /// whenever verification is not available or not yet wired — fail closed, never "assume ok".
    SignatureUnverified(String),
    /// The signature was checked and did NOT verify.
    SignatureInvalid(String),
    /// A validly signed roster OLDER than the highest version this node has ever accepted for
    /// this cluster (the persisted high-water). Equal is allowed — that is a plain restart.
    BelowHighWater { high_water: u64, offered: u64 },
    /// The persisted high-water could not be read, parsed or written. Fail closed: a floor we
    /// cannot read is never treated as "no floor".
    HighWater(String),
    /// The roster sets an `op_thresholds` value this build cannot enforce. A request carries ONE
    /// operator signature, so only threshold 1 is meaningful; anything else would promise a
    /// co-signing quorum that no code checks.
    UnsupportedThreshold { op: String, threshold: u32 },
}

impl std::fmt::Display for RosterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RosterError::Missing(p) => write!(f, "roster file missing: {p} (fail closed — the admin surface serves nothing)"),
            RosterError::Malformed(e) => write!(f, "roster file malformed: {e}"),
            RosterError::Empty => write!(f, "roster has no operators — fail closed, this is not 'allow anyone'"),
            RosterError::WrongCluster { file, running } => write!(f, "roster is for cluster {file} but this node runs {running}"),
            RosterError::Rollback { in_force, offered } => write!(f, "roster rollback refused: version {offered} is not newer than the {in_force} in force"),
            RosterError::SignatureUnverified(w) => write!(f, "roster signature NOT verified ({w}) — refusing to trust it"),
            RosterError::SignatureInvalid(w) => write!(f, "roster signature did not verify: {w}"),
            RosterError::BelowHighWater { high_water, offered } => write!(f, "roster version {offered} is older than the highest version this node has accepted ({high_water}) — refused"),
            RosterError::HighWater(w) => write!(f, "roster version high-water unusable: {w} (fail closed)"),
            RosterError::UnsupportedThreshold { op, threshold } => write!(f, "roster sets op_thresholds.{op} = {threshold}, but only 1 is supported: an admin request carries a single operator signature, so a multi-operator threshold cannot be enforced"),
        }
    }
}

impl std::error::Error for RosterError {}

/// One operator: the handle, the XRPL r-address their request signatures derive to, and the set
/// of admin operations they may REQUEST (the capability list — `can_op`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct OperatorEntry {
    pub handle: String,
    pub xrpl_address: String,
    /// The admin operations this operator may request. An operator with an empty `ops` is on the
    /// roster but may request nothing — valid (e.g. a decommissioned operator kept for the record).
    #[serde(default)]
    pub ops: Vec<String>,
}

/// The roster as parsed from the TOML file. `version` and `cluster_escrow` are the chain/binding
/// fields; `operators` is the authority set.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Roster {
    /// Monotonic. A node refuses to load a roster whose version is not strictly greater than the
    /// one already in force — anti-rollback, mirroring the enclave's epoch check. Across
    /// restarts the floor is the persisted high-water (`HighWater`): a roster older than the
    /// highest version ever accepted for this cluster is refused; the same version is accepted
    /// (a restart with an unchanged roster).
    pub version: u64,
    /// The escrow r-address this roster authorizes. A roster for one cluster must not authorize
    /// another; checked against the node's running escrow.
    pub cluster_escrow: String,
    pub operators: Vec<OperatorEntry>,
    /// Per-op threshold: how many DISTINCT operators must co-sign that op. Absent ⇒ 1.
    ///
    /// NOT ENFORCEABLE YET, so REFUSED above 1: an admin request carries exactly one operator
    /// signature (`X-XRPL-Address` + `X-XRPL-Signature`, checked by
    /// `auth::verify_operator_request`), and there is no request format that carries several. A
    /// roster setting any value other than 1 is refused at load (`UnsupportedThreshold`), so the
    /// field never silently promises a quorum that nothing checks. The field stays in the format
    /// so a multi-signature request layer can land later without a reshape.
    #[serde(default)]
    pub op_thresholds: std::collections::BTreeMap<String, u32>,
}

impl Roster {
    /// Parse a roster from TOML text. Does NOT verify the signature or any invariant beyond
    /// shape — `load` does that. Separated so the parse is unit-testable without a file.
    pub fn parse(text: &str) -> Result<Roster, RosterError> {
        toml::from_str(text).map_err(|e| RosterError::Malformed(e.to_string()))
    }

    /// May this address request this op? The single-membership check that replaces the
    /// `signers[]` allowlist. Case-sensitive on the r-address, as XRPL addresses are.
    pub fn can_op(&self, xrpl_address: &str, op: &str) -> bool {
        self.operators
            .iter()
            .any(|o| o.xrpl_address == xrpl_address && o.ops.iter().any(|x| x == op))
    }

    /// The allowlist for a given op: the r-addresses permitted to request it. This is what an
    /// admin surface hands `verify_operator_request` in place of `signers[]`. Defined in terms of
    /// `can_op` so the per-request check and the allowlist can never disagree.
    pub fn allowlist_for(&self, op: &str) -> Vec<String> {
        self.operators
            .iter()
            .filter(|o| self.can_op(&o.xrpl_address, op))
            .map(|o| o.xrpl_address.clone())
            .collect()
    }

    /// Enforce the invariants that do not need the signature: non-empty, cluster binding, and
    /// anti-rollback. (There is deliberately NO cannot-lock-itself-out check — see the note in
    /// the body; under option 3 that failure mode is unreachable.) The signature is checked
    /// separately by `load` BEFORE this is trusted.
    fn check_invariants(
        &self,
        running_escrow: &str,
        version_in_force: Option<u64>,
    ) -> Result<(), RosterError> {
        if self.operators.is_empty() {
            return Err(RosterError::Empty);
        }
        if self.cluster_escrow != running_escrow {
            return Err(RosterError::WrongCluster {
                file: self.cluster_escrow.clone(),
                running: running_escrow.to_string(),
            });
        }
        // op_thresholds: only 1 is enforceable (one signature per request). Refuse anything else
        // rather than carry a quorum promise the request layer does not keep.
        if let Some((op, &threshold)) = self.op_thresholds.iter().find(|(_, &t)| t != 1) {
            return Err(RosterError::UnsupportedThreshold {
                op: op.clone(),
                threshold,
            });
        }
        if let Some(in_force) = version_in_force {
            if self.version <= in_force {
                return Err(RosterError::Rollback {
                    in_force,
                    offered: self.version,
                });
            }
        }
        // NO cannot-lock-itself-out check. Under option 3 the NEXT roster is signed by the
        // external baked operator.pub, not by the listed operators, so a roster whose operators
        // can govern nothing is still succeedable by a fresh operator.pub-signed version — the
        // lock-out failure mode is unreachable. A check for it would imply a self-governance
        // property the system deliberately does not have (auditor RESP 2026-10-09, Q4).
        Ok(())
    }
}

/// The op name an admin ROUTE maps to, for the per-op `can_op` check: everything after
/// `/admin/`. `/admin/membership-change` → `membership-change`; `/admin/safe/projection` →
/// `safe/projection`. A roster lists exactly these strings in each operator's `ops`. A path with
/// no `/admin/` segment returns the path unchanged — an op no operator holds, so it fails closed.
pub fn op_for_admin_path(path: &str) -> &str {
    let p = path.trim_start_matches('/');
    p.strip_prefix("admin/").unwrap_or(p)
}

/// The admin surfaces' shared authority: the loaded roster, or `None` when none is configured or
/// it failed to load. `None` is fail-closed — every allowlist it produces is empty, and
/// `verify_operator_request` refuses an empty allowlist. This is the one object every admin
/// router layers `operator_only` against, replacing the per-surface `signers[]` lists.
pub struct RosterAuthority {
    roster: Option<Roster>,
}

impl RosterAuthority {
    pub fn new(roster: Roster) -> Self {
        Self {
            roster: Some(roster),
        }
    }

    /// A fail-closed authority: no roster, so every surface serves nothing. This is what an admin
    /// listener is given when no roster is configured or the roster did not load/verify — the
    /// surface comes up refusing everything, never open.
    pub fn fail_closed() -> Self {
        Self { roster: None }
    }

    /// The r-addresses permitted to request the op this admin path maps to. Empty when there is
    /// no roster or no operator holds the op — both fail closed at `verify_operator_request`.
    pub fn allowlist_for_path(&self, admin_path: &str) -> Vec<String> {
        let op = op_for_admin_path(admin_path);
        self.roster
            .as_ref()
            .map(|r| r.allowlist_for(op))
            .unwrap_or_default()
    }

    /// The loaded roster's version, for logging/status. None when fail-closed.
    pub fn version(&self) -> Option<u64> {
        self.roster.as_ref().map(|r| r.version)
    }
}

/// The fixed SSHSIG identity and namespace for perp rosters. The namespace is load-bearing:
/// SSHSIG binds it into the signature, so a roster signed under `phoenix-roster` cannot verify
/// here — cross-cluster domain separation (auditor RESP 2026-10-09, Q2/Q3).
const ROSTER_IDENTITY: &str = "perp-cluster-operator";
const ROSTER_NAMESPACE: &str = "perp-roster";

/// Build an ssh `allowed_signers` line from a baked `operator.pub`.
///
/// `ssh-keygen -Y verify` consumes `<principal> <algo> <base64> [comment]`. A bare public key
/// file is `<algo> <base64> [comment]` with no principal, so prepend the fixed identity when the
/// first token is a bare algorithm; otherwise take the line verbatim (it already has a principal).
/// Mirrors sgx-dev's `allowed_signers_from_pubkey`.
fn allowed_signers_line(pubkey_line: &str) -> String {
    let t = pubkey_line.trim();
    let first = t.split_whitespace().next().unwrap_or("");
    let is_bare_algo =
        first.starts_with("ssh-") || first.starts_with("ecdsa-") || first.starts_with("sk-");
    if is_bare_algo {
        format!("{ROSTER_IDENTITY} {t}")
    } else {
        t.to_string()
    }
}

/// Fail closed unless `ssh-keygen` is present AND supports `-Y verify` (OpenSSH >= 8.1). An old
/// or absent binary must not silently degrade into a verifier that always errs OR always passes —
/// the caller gets a clear SignatureUnverified so the operator knows the tool, not the roster, is
/// the problem. (auditor RESP Q3, condition 4.)
pub fn probe_ssh_keygen() -> Result<(), RosterError> {
    // `ssh-keygen -Y` with no subcommand prints a usage listing the Y-subcommands on a supporting
    // build; we look for `verify` in it. We do NOT depend on the exit code here (usage exits
    // non-zero), only on the capability string — this is a capability probe, not the gate.
    let out = Command::new("ssh-keygen")
        .arg("-Y")
        .output()
        .map_err(|e| RosterError::SignatureUnverified(format!("ssh-keygen not runnable: {e}")))?;
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    if text.contains("verify") {
        Ok(())
    } else {
        Err(RosterError::SignatureUnverified(
            "ssh-keygen does not support `-Y verify` (needs OpenSSH >= 8.1)".to_string(),
        ))
    }
}

/// A user-private directory to materialize the allowed_signers in, created 0700 if absent.
///
/// Prefers `$XDG_RUNTIME_DIR` (per-user 0700 on systemd hosts), else `$HOME/.cache`. Both have a
/// user-private PARENT, so no other user can rename our file away mid-verify — which bare /tmp,
/// when non-sticky, cannot promise. If neither is set we FAIL CLOSED rather than use /tmp: a
/// verify we cannot place safely must refuse, not relocate to an unsafe spot.
fn private_runtime_dir() -> Result<std::path::PathBuf, RosterError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))
        .ok_or_else(|| {
            RosterError::SignatureUnverified(
                "no XDG_RUNTIME_DIR or HOME for a private runtime dir — refusing to use /tmp"
                    .into(),
            )
        })?;
    let dir = base.join("perp-roster");
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| {
                RosterError::SignatureUnverified(format!("cannot create {}: {e}", dir.display()))
            })?;
    }
    // Enforce 0700 whether we just made it or it pre-existed.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
        RosterError::SignatureUnverified(format!("cannot secure {}: {e}", dir.display()))
    })?;
    Ok(dir)
}

/// Verify the detached SSHSIG over the roster file against the baked operator public key, by
/// mirroring `ssh-keygen -Y verify` exactly (auditor RESP 2026-10-09, Q1/Q3).
///
/// The four fail-closed conditions, each from the RESP:
///   1. argv array, never `sh -c` — no shell parsing of any path.
///   2. the ssh-keygen EXIT STATUS is the only gate; stdout is never scanned for "Good signature".
///   3. any spawn / IO / missing-binary error ⇒ SignatureUnverified (fail closed).
///   4. the allowed_signers file is materialized 0600 in a PRIVATE, USER-OWNED runtime dir —
///      never /tmp. A world-writable allowed_signers is a TOCTOU: an attacker races to replace
///      it with their own pubkey and the roster then "verifies". The random name + O_EXCL + 0600
///      close the file race, but only while the PARENT is sticky or owner-only — and in a
///      non-sticky world-writable /tmp any user can rename our file away regardless of its mode.
///      So we place it under `$XDG_RUNTIME_DIR` / `$HOME/.cache` (user-private), and FAIL CLOSED
///      rather than fall back to /tmp. The payload (the roster TOML) goes on STDIN, never a
///      second temp file. (auditor RESP residual 1, 2026-10-09.)
fn verify_roster_signature(
    roster_bytes: &[u8],
    sig_path: &Path,
    allowed_signers_pubkey: &str,
) -> Result<(), RosterError> {
    let runtime_dir = private_runtime_dir()?;
    // 0600 allowed_signers inside the user-private runtime dir (never /tmp).
    let mut allowed = tempfile::Builder::new()
        .prefix("perp-roster-allowed-signers")
        .tempfile_in(&runtime_dir)
        .map_err(|e| {
            RosterError::SignatureUnverified(format!("cannot materialize allowed_signers: {e}"))
        })?;
    allowed
        .write_all(allowed_signers_line(allowed_signers_pubkey).as_bytes())
        .and_then(|_| allowed.write_all(b"\n"))
        .and_then(|_| allowed.flush())
        .map_err(|e| {
            RosterError::SignatureUnverified(format!("cannot write allowed_signers: {e}"))
        })?;

    // (1) argv array. (payload on stdin, not a temp file.)
    let mut child = Command::new("ssh-keygen")
        .arg("-Y")
        .arg("verify")
        .arg("-f")
        .arg(allowed.path())
        .arg("-I")
        .arg(ROSTER_IDENTITY)
        .arg("-n")
        .arg(ROSTER_NAMESPACE)
        .arg("-s")
        .arg(sig_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| RosterError::SignatureUnverified(format!("cannot spawn ssh-keygen: {e}")))?; // (3)

    // Feed the roster bytes to verify on stdin.
    {
        let mut stdin = child.stdin.take().ok_or_else(|| {
            RosterError::SignatureUnverified("ssh-keygen stdin unavailable".into())
        })?;
        stdin.write_all(roster_bytes).map_err(|e| {
            RosterError::SignatureUnverified(format!("cannot write roster to ssh-keygen: {e}"))
        })?;
        // stdin dropped here → EOF
    }

    let status = child.wait().map_err(|e| {
        RosterError::SignatureUnverified(format!("ssh-keygen did not complete: {e}"))
    })?; // (3)

    // (2) exit status IS the gate.
    if status.success() {
        Ok(())
    } else {
        Err(RosterError::SignatureInvalid(format!(
            "ssh-keygen -Y verify rejected the signature (exit {:?})",
            status.code()
        )))
    }
}

/// Load a roster from disk, verify its signature, and enforce every invariant. Returns the roster
/// only if ALL pass. Any failure is fail-closed: the caller gets an error and must serve nothing.
///
/// `roster_path`  the `cluster_roster.vN.toml`
/// `sig_path`     its detached SSHSIG
/// `allowed_signers_path`  the baked operator.pub, as an ssh allowed_signers file
/// `running_escrow`  the escrow this node actually runs, for the cluster-binding check
/// `version_in_force`  the version already loaded, for anti-rollback (None at first load)
/// TEST-ONLY: a file-supplied key. Production goes through `load_baked`, whose trust root is
/// compiled in — this path does not exist in a release build.
#[cfg(test)]
pub fn load(
    roster_path: &Path,
    sig_path: &Path,
    operator_pub_path: &Path,
    running_escrow: &str,
    version_in_force: Option<u64>,
) -> Result<Roster, RosterError> {
    let bytes = read_roster(roster_path)?;
    let pubkey = std::fs::read_to_string(operator_pub_path).map_err(|e| {
        // A missing key is fail-closed, not "skip verification".
        RosterError::SignatureUnverified(format!(
            "operator.pub unreadable at {}: {e}",
            operator_pub_path.display()
        ))
    })?;
    // A one-role authority from the file (fail closed if it is not exactly one ed25519 key).
    let raw = ed25519_raw_from_ssh_pubkey(&pubkey).ok_or_else(|| {
        RosterError::SignatureUnverified(format!(
            "operator.pub at {} is not an ssh-ed25519 public key",
            operator_pub_path.display()
        ))
    })?;
    let authority = crate::gov_authority::GovAuthority::new(vec![raw], 1)
        .map_err(|e| RosterError::SignatureUnverified(e.to_string()))?;
    load_bytes_with_authority(
        &bytes,
        sig_path,
        &authority,
        running_escrow,
        version_in_force,
    )
}

/// Read the roster first, so a missing roster keeps its own distinct cause (`Missing`).
fn read_roster(roster_path: &Path) -> Result<Vec<u8>, RosterError> {
    std::fs::read(roster_path)
        .map_err(|e| RosterError::Missing(format!("{}: {e}", roster_path.display())))
}

/// The production loader. The trust root is the governance authority COMPILED INTO this binary
/// (`gov_authority`: the role keys + threshold, byte-identical to the enclave's bake input), never
/// a file on the node: the signature file must carry SSHSIGs by at least the threshold of DISTINCT
/// role keys (`verify_roster_bundle`). Not a file, because a deploy-time `operator.pub` is
/// writable by whoever runs the node, so trusting it let anyone with that access re-sign the
/// operator set (REQ roster-trust-boundary, finding 2). `cross_check_pub` is the legacy `--operator-pub` file,
/// still accepted so existing start scripts keep working. It is NOT trusted: if given, it must
/// encode one of the baked role keys, otherwise the load refuses instead of silently ignoring it.
pub fn load_baked(
    roster_path: &Path,
    sig_path: &Path,
    cross_check_pub: Option<&Path>,
    running_escrow: &str,
    version_in_force: Option<u64>,
) -> Result<Roster, RosterError> {
    if let Some(p) = cross_check_pub {
        let line = std::fs::read_to_string(p).map_err(|e| {
            RosterError::SignatureUnverified(format!(
                "--operator-pub {} unreadable: {e}",
                p.display()
            ))
        })?;
        match ed25519_raw_from_ssh_pubkey(&line) {
            Some(raw)
                if crate::gov_authority::GovAuthority::baked()
                    .role_of(&raw)
                    .is_some() => {}
            _ => {
                return Err(RosterError::SignatureUnverified(format!(
                    "--operator-pub {} does not encode the compiled-in governance key — refusing \
                     (the file is no longer a trust root; drop the flag or fix the file)",
                    p.display()
                )))
            }
        }
    }
    let bytes = read_roster(roster_path)?;
    load_bytes_with_authority(
        &bytes,
        sig_path,
        &crate::gov_authority::GovAuthority::baked(),
        running_escrow,
        version_in_force,
    )
}

/// Extract the raw 32-byte ed25519 key from an OpenSSH public-key line, with or without a
/// leading principal. `None` for anything that is not exactly one well-formed ssh-ed25519 key.
fn ed25519_raw_from_ssh_pubkey(line: &str) -> Option<[u8; 32]> {
    use base64::Engine;
    let mut toks = line.split_whitespace();
    let mut t = toks.next()?;
    if t != "ssh-ed25519" {
        t = toks.next()?; // first token was a principal
        if t != "ssh-ed25519" {
            return None;
        }
    }
    let blob = base64::engine::general_purpose::STANDARD
        .decode(toks.next()?)
        .ok()?;
    let rd = |b: &[u8], at: usize| -> Option<usize> {
        let s: [u8; 4] = b.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(u32::from_be_bytes(s) as usize)
    };
    let alen = rd(&blob, 0)?;
    let aend = 4usize.checked_add(alen)?;
    if blob.get(4..aend)? != b"ssh-ed25519" {
        return None;
    }
    let klen = rd(&blob, aend)?;
    let kstart = aend.checked_add(4)?;
    let kend = kstart.checked_add(klen)?;
    if klen != 32 || kend != blob.len() {
        return None;
    }
    blob.get(kstart..kend)?.try_into().ok()
}

/// Verify the roster's signature BUNDLE: one armored SSHSIG per governance role, concatenated in
/// `sig_path`. Fail closed: every block must be an SSHSIG by one of `authority`'s role keys and must
/// pass `ssh-keygen -Y verify` (`verify_roster_signature`, all four conditions) against THAT role's
/// key; a block by any other key, or one that does not verify, refuses the whole bundle. The same
/// role signing twice counts once; fewer than the threshold of distinct roles refuses.
fn verify_roster_bundle(
    roster_bytes: &[u8],
    sig_path: &Path,
    authority: &crate::gov_authority::GovAuthority,
) -> Result<(), RosterError> {
    const MAX_SIG_FILE: u64 = 64 * 1024;
    let meta = std::fs::metadata(sig_path).map_err(|e| {
        RosterError::SignatureUnverified(format!("{} unreadable: {e}", sig_path.display()))
    })?;
    if meta.len() > MAX_SIG_FILE {
        return Err(RosterError::SignatureInvalid(format!(
            "{} is larger than {MAX_SIG_FILE} bytes",
            sig_path.display()
        )));
    }
    let text = std::fs::read_to_string(sig_path).map_err(|e| {
        RosterError::SignatureUnverified(format!("{} unreadable: {e}", sig_path.display()))
    })?;
    let blocks = crate::gov_authority::split_sshsig_blocks(&text)
        .map_err(|e| RosterError::SignatureInvalid(format!("{}: {e}", sig_path.display())))?;
    let runtime_dir = private_runtime_dir()?;
    let mut roles = std::collections::BTreeSet::new();
    for (i, block) in blocks.iter().enumerate() {
        let signer = crate::gov_authority::sshsig_signer_ed25519(block).ok_or_else(|| {
            RosterError::SignatureInvalid(format!(
                "signature #{} is not an ssh-ed25519 SSHSIG",
                i + 1
            ))
        })?;
        let role = authority.role_of(&signer).ok_or_else(|| {
            RosterError::SignatureInvalid(format!(
                "signature #{} is by a key that is not a governance role",
                i + 1
            ))
        })?;
        // 0600, in the user-private runtime dir, like the allowed_signers file.
        let mut f = tempfile::Builder::new()
            .prefix("perp-roster-sig")
            .tempfile_in(&runtime_dir)
            .map_err(|e| {
                RosterError::SignatureUnverified(format!("cannot materialize a signature: {e}"))
            })?;
        f.write_all(block.as_bytes())
            .and_then(|_| f.flush())
            .map_err(|e| {
                RosterError::SignatureUnverified(format!("cannot write a signature: {e}"))
            })?;
        verify_roster_signature(
            roster_bytes,
            f.path(),
            &crate::gov_authority::ed25519_ssh_pub_line(&signer),
        )?;
        roles.insert(role);
    }
    if roles.len() < authority.threshold() {
        return Err(RosterError::SignatureInvalid(format!(
            "{} of the required {} distinct governance roles signed the roster",
            roles.len(),
            authority.threshold()
        )));
    }
    Ok(())
}

fn load_bytes_with_authority(
    bytes: &[u8],
    sig_path: &Path,
    authority: &crate::gov_authority::GovAuthority,
    running_escrow: &str,
    version_in_force: Option<u64>,
) -> Result<Roster, RosterError> {
    // Signature FIRST, over the RAW bytes: an unverified file's contents are never parsed into
    // authority. (Kept deliberately stronger than sgx-dev's parse-first — auditor RESP.)
    verify_roster_bundle(bytes, sig_path, authority)?;
    let text = std::str::from_utf8(bytes)
        .map_err(|e| RosterError::Malformed(format!("roster is not UTF-8: {e}")))?;
    let roster = Roster::parse(text)?;
    roster.check_invariants(running_escrow, version_in_force)?;
    Ok(roster)
}

/// The persisted roster-version high-water: per cluster escrow, the highest roster version this
/// node has ever accepted. It survives restarts, so a validly signed but OLDER roster put back in
/// place of the current one is refused on the next start, not silently accepted.
///
/// On disk: a small JSON object `{"floors": {"<cluster_escrow>": <version>, ...}}`, written
/// durably (temp sibling, fsync, rename, fsync the directory). Keyed by escrow so a re-genesis
/// onto a new escrow (whose rosters restart at a low version) is not blocked by the old
/// cluster's floor, while the old floor is kept.
///
/// Missing file ⇒ no floor yet (first load). Present but unreadable, oversized or unparseable ⇒
/// `RosterError::HighWater`: fail closed, never "reset to no floor".
pub struct HighWater {
    path: std::path::PathBuf,
}

#[derive(Debug, Default, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HighWaterFile {
    floors: std::collections::BTreeMap<String, u64>,
}

/// A high-water file is a handful of entries; anything larger is not ours.
const HIGH_WATER_MAX_BYTES: u64 = 64 * 1024;

impl HighWater {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_file(&self) -> Result<Option<HighWaterFile>, RosterError> {
        use std::io::Read;
        let f = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(RosterError::HighWater(format!(
                    "{} unreadable: {e}",
                    self.path.display()
                )))
            }
        };
        // Bounded read: take one byte past the cap so an oversized file is detected, not
        // truncated into something that parses.
        let mut bytes = Vec::new();
        f.take(HIGH_WATER_MAX_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| {
                RosterError::HighWater(format!("{} unreadable: {e}", self.path.display()))
            })?;
        let len_ok = u64::try_from(bytes.len()).is_ok_and(|n| n <= HIGH_WATER_MAX_BYTES);
        if !len_ok {
            return Err(RosterError::HighWater(format!(
                "{} exceeds {HIGH_WATER_MAX_BYTES} bytes",
                self.path.display()
            )));
        }
        let file: HighWaterFile = serde_json::from_slice(&bytes).map_err(|e| {
            RosterError::HighWater(format!("{} is corrupt: {e}", self.path.display()))
        })?;
        Ok(Some(file))
    }

    /// The floor for this cluster: `None` when nothing was ever accepted for it.
    pub fn floor(&self, cluster_escrow: &str) -> Result<Option<u64>, RosterError> {
        Ok(self
            .read_file()?
            .and_then(|f| f.floors.get(cluster_escrow).copied()))
    }

    /// Raise this cluster's floor to `version`. Never lowers it; a no-op (no write at all) when
    /// the floor is already `version` or higher, so an unchanged restart needs no writable disk.
    pub fn raise(&self, cluster_escrow: &str, version: u64) -> Result<(), RosterError> {
        let mut file = self.read_file()?.unwrap_or_default();
        if file
            .floors
            .get(cluster_escrow)
            .is_some_and(|&cur| cur >= version)
        {
            return Ok(());
        }
        file.floors.insert(cluster_escrow.to_string(), version);
        let bytes = serde_json::to_vec(&file)
            .map_err(|e| RosterError::HighWater(format!("cannot encode: {e}")))?;
        self.write_durable(&bytes)
    }

    fn write_durable(&self, bytes: &[u8]) -> Result<(), RosterError> {
        let err = |what: &str, p: &Path, e: std::io::Error| {
            RosterError::HighWater(format!("{what} {}: {e}", p.display()))
        };
        let tmp = self.path.with_extension("tmp");
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .map_err(|e| err("cannot create", &tmp, e))?;
            f.write_all(bytes)
                .map_err(|e| err("cannot write", &tmp, e))?;
            f.sync_all().map_err(|e| err("cannot sync", &tmp, e))?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| err("cannot rename into", &self.path, e))?;
        let dir = match self.path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| err("cannot sync directory", dir, e))?;
        Ok(())
    }
}

/// Load a roster under the persisted high-water. Every roster load — the start-up load and any
/// future reload — goes through here, so they share one floor.
///
///   1. Read the floor FIRST. A corrupt/unreadable high-water fails closed before the roster
///      is even read.
///   2. `loader` does the full signed load (signature, parse, invariants).
///   3. A roster older than the floor is refused (`BelowHighWater`); the same version passes.
///   4. The floor is raised to the accepted version, durably. If that write fails the roster is
///      NOT returned: an accepted-but-unrecorded version would let the next restart go back.
pub fn load_with_high_water(
    high_water: &HighWater,
    running_escrow: &str,
    loader: impl FnOnce() -> Result<Roster, RosterError>,
) -> Result<Roster, RosterError> {
    let floor = high_water.floor(running_escrow)?;
    let roster = loader()?;
    if let Some(hw) = floor {
        if roster.version < hw {
            return Err(RosterError::BelowHighWater {
                high_water: hw,
                offered: roster.version,
            });
        }
    }
    high_water.raise(running_escrow, roster.version)?;
    Ok(roster)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ESCROW: &str = "rfYnJDSAeFuDCUTq2oYbckbJcz3gAJTNCd";

    fn roster_toml(version: u64, ops_a: &str) -> String {
        format!(
            r#"
version = {version}
cluster_escrow = "{ESCROW}"

[[operators]]
handle = "alice"
xrpl_address = "rAlice00000000000000000000000000000"
ops = ["{ops_a}"]

[[operators]]
handle = "bob"
xrpl_address = "rBob000000000000000000000000000000"
ops = ["membership-change"]
"#
        )
    }

    fn parse_ok(version: u64) -> Roster {
        Roster::parse(&roster_toml(version, "mrenclave-govern")).expect("valid roster must parse")
    }

    #[test]
    fn can_op_is_per_operator_and_per_op() {
        let r = parse_ok(1);
        assert!(r.can_op("rAlice00000000000000000000000000000", "mrenclave-govern"));
        assert!(r.can_op("rBob000000000000000000000000000000", "membership-change"));
        // bob may NOT mrenclave-govern; alice may NOT the op bob has only if she lacks it
        assert!(!r.can_op("rBob000000000000000000000000000000", "mrenclave-govern"));
        // a stranger is never permitted
        assert!(!r.can_op("rStranger0000000000000000000000000", "membership-change"));
    }

    #[test]
    fn allowlist_for_an_op_is_exactly_the_operators_with_it() {
        let r = parse_ok(1);
        let al = r.allowlist_for("membership-change");
        // both alice (via her ops) and bob have membership-change? alice has mrenclave-govern +
        // roster-govern only; bob has membership-change. So just bob.
        assert_eq!(al, vec!["rBob000000000000000000000000000000".to_string()]);
    }

    #[test]
    fn an_empty_roster_is_fail_closed() {
        let r = Roster {
            version: 1,
            cluster_escrow: ESCROW.into(),
            operators: vec![],
            op_thresholds: Default::default(),
        };
        assert_eq!(r.check_invariants(ESCROW, None), Err(RosterError::Empty));
    }

    #[test]
    fn a_roster_for_another_cluster_is_refused() {
        let r = parse_ok(1);
        match r.check_invariants("rOtherClusterEscrow0000000000000000", None) {
            Err(RosterError::WrongCluster { .. }) => {}
            other => panic!("expected WrongCluster, got {other:?}"),
        }
    }

    #[test]
    fn a_rollback_is_refused_but_a_newer_version_passes() {
        let r5 = parse_ok(5);
        // offering version 5 when 5 is already in force is a replay
        assert_eq!(
            r5.check_invariants(ESCROW, Some(5)),
            Err(RosterError::Rollback {
                in_force: 5,
                offered: 5
            })
        );
        // and an older one
        assert_eq!(
            parse_ok(4).check_invariants(ESCROW, Some(5)),
            Err(RosterError::Rollback {
                in_force: 5,
                offered: 4
            })
        );
        // strictly newer passes
        parse_ok(6)
            .check_invariants(ESCROW, Some(5))
            .expect("a newer version must load");
        // first load (nothing in force) passes
        parse_ok(1)
            .check_invariants(ESCROW, None)
            .expect("first load must pass");
    }

    #[test]
    fn op_for_admin_path_strips_the_admin_prefix() {
        assert_eq!(
            op_for_admin_path("/admin/membership-change"),
            "membership-change"
        );
        assert_eq!(
            op_for_admin_path("/admin/safe/projection"),
            "safe/projection"
        );
        assert_eq!(
            op_for_admin_path("/admin/mrenclave-govern"),
            "mrenclave-govern"
        );
        // a non-admin path maps to itself — an op no operator holds, so fail-closed
        assert_eq!(op_for_admin_path("/v1/system/status"), "v1/system/status");
    }

    #[test]
    fn a_fail_closed_authority_permits_no_one() {
        let a = RosterAuthority::fail_closed();
        assert!(a.allowlist_for_path("/admin/membership-change").is_empty());
        assert_eq!(a.version(), None);
    }

    #[test]
    fn an_authority_hands_out_exactly_the_per_op_allowlist() {
        let r = parse_ok(3);
        let a = RosterAuthority::new(r);
        // bob holds membership-change; the path maps to that op
        assert_eq!(
            a.allowlist_for_path("/admin/membership-change"),
            vec!["rBob000000000000000000000000000000".to_string()]
        );
        // an op nobody holds → empty → fail closed
        assert!(a.allowlist_for_path("/admin/nobody-has-this").is_empty());
        assert_eq!(a.version(), Some(3));
    }

    #[test]
    fn allowed_signers_line_prepends_identity_only_for_a_bare_key() {
        let bare = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAImock bob@host";
        assert_eq!(
            allowed_signers_line(bare),
            format!("{ROSTER_IDENTITY} {bare}")
        );
        // already has a principal (first token is not a bare algo) -> verbatim
        let with_principal = "someone ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAImock";
        assert_eq!(allowed_signers_line(with_principal), with_principal);
    }

    #[test]
    fn a_missing_roster_file_is_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let rp = dir.path().join("nope.toml");
        let sp = dir.path().join("nope.sig");
        let ap = dir.path().join("operator.pub");
        match load(&rp, &sp, &ap, ESCROW, None) {
            Err(RosterError::Missing(_)) => {}
            other => panic!("a missing roster must fail closed, got {other:?}"),
        }
    }

    // ---- SSHSIG verification, against a REAL ssh-keygen ----------------------------------------
    //
    // These need `ssh-keygen` with `-Y sign/verify` (OpenSSH >= 8.1). If it is not present the
    // test self-skips rather than failing a dev box that lacks it — but CI has it, and the probe
    // test below asserts the capability is detected so a silent skip cannot hide a regression.

    /// Generate an ed25519 keypair and SSHSIG-sign `payload` under `namespace`. Returns
    /// (pubkey_line, sig_path, _tmpdir-kept-alive). Mirrors how a real operator signs a roster.
    fn ssh_sign(
        payload: &[u8],
        namespace: &str,
        identity: &str,
    ) -> Option<(String, std::path::PathBuf, tempfile::TempDir)> {
        if probe_ssh_keygen().is_err() {
            return None;
        }
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("id");
        // -N "" no passphrase, -C identity as the comment
        let ok = Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-N", "", "-C", identity, "-f"])
            .arg(&key)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        if !ok.success() {
            return None;
        }
        let payload_path = d.path().join("payload");
        std::fs::write(&payload_path, payload).unwrap();
        // ssh-keygen -Y sign -f <key> -n <namespace> <payload>  → writes <payload>.sig
        let signed = Command::new("ssh-keygen")
            .args(["-Y", "sign", "-n", namespace, "-f"])
            .arg(&key)
            .arg(&payload_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        if !signed.success() {
            return None;
        }
        let pubkey = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        let sig = payload_path.with_file_name("payload.sig");
        Some((pubkey, sig, d))
    }

    /// Skip the SSHSIG tests when `ssh-keygen -Y` is unavailable — BUT NEVER in CI. A silent skip
    /// on the authority verify is a false green, so when `CI` is set, an unavailable ssh-keygen
    /// FAILS the run instead of skipping. (auditor RESP residual 3, 2026-10-09.)
    fn skip_sshsig_unavailable(which: &str) -> bool {
        if probe_ssh_keygen().is_ok() {
            return false;
        }
        if std::env::var_os("CI").is_some() {
            panic!("CI: ssh-keygen -Y unavailable — the {which} SSHSIG test would skip, which is a false green on the authority verify");
        }
        eprintln!("ssh-keygen -Y unavailable (not CI); skipping {which} SSHSIG test");
        true
    }

    /// THE MANDATORY POSITIVE CASE. Without a green here, an always-Err verify would pass every
    /// tamper test below (the hollow-verifier trap). A good roster, signed with a key baked as
    /// operator.pub, in the perp-roster namespace, MUST verify.
    #[test]
    fn a_correctly_signed_roster_verifies_and_loads() {
        if skip_sshsig_unavailable("positive") {
            return;
        }
        let bytes = roster_toml(7, "mrenclave-govern").into_bytes();
        let (pubkey, sig, _d) =
            ssh_sign(&bytes, ROSTER_NAMESPACE, ROSTER_IDENTITY).expect("ssh-keygen available");
        let dir = tempfile::tempdir().unwrap();
        let rp = dir.path().join("cluster_roster.v7.toml");
        std::fs::write(&rp, &bytes).unwrap();
        let ap = dir.path().join("operator.pub");
        std::fs::write(&ap, &pubkey).unwrap();
        let r = load(&rp, &sig, &ap, ESCROW, None).expect("a correctly signed roster must load");
        assert_eq!(r.version, 7);
        assert!(r.can_op("rBob000000000000000000000000000000", "membership-change"));
    }

    /// The baked role-1 line must decode back to exactly the compiled-in role-1 key.
    #[test]
    fn baked_role_pub_line_roundtrips_to_the_baked_role_key() {
        let role1 = crate::gov_authority::BAKED_GOV_ROLE_PUBS[0];
        assert_eq!(
            ed25519_raw_from_ssh_pubkey(&crate::gov_authority::ed25519_ssh_pub_line(&role1)),
            Some(role1)
        );
    }

    /// The operator.pub content deployed on the nodes today (a PUBLIC key, with its comment)
    /// must pass the cross-check, or every existing start script would fail closed on the next
    /// restart.
    #[test]
    fn the_deployed_operator_pub_line_matches_the_baked_key() {
        let deployed = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILSLvDUzjfQaCesyDRjO+P94ieSbLku/ISlVSm2hGV5l perp-cluster-operator\n";
        let role1 = crate::gov_authority::BAKED_GOV_ROLE_PUBS[0];
        assert_eq!(ed25519_raw_from_ssh_pubkey(deployed), Some(role1));
        // also in allowed_signers form (principal first)
        let principal_first = format!(
            "perp-cluster-operator {}",
            crate::gov_authority::ed25519_ssh_pub_line(&role1)
        );
        assert_eq!(ed25519_raw_from_ssh_pubkey(&principal_first), Some(role1));
    }

    /// The production loader keeps the distinct cause for a missing roster.
    #[test]
    fn load_baked_reports_a_missing_roster_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let rp = dir.path().join("nope.toml");
        let sp = dir.path().join("nope.sig");
        match load_baked(&rp, &sp, None, ESCROW, None) {
            Err(RosterError::Missing(_)) => {}
            other => panic!("a missing roster must fail closed as Missing, got {other:?}"),
        }
    }

    /// A non-baked `--operator-pub` is refused BEFORE anything else is read: the file is a
    /// cross-check, never a trust root (finding 2).
    #[test]
    fn load_baked_refuses_a_foreign_operator_pub() {
        let dir = tempfile::tempdir().unwrap();
        let ap = dir.path().join("operator.pub");
        // a valid ssh-ed25519 line for a DIFFERENT key (baked key with its first byte flipped)
        let mut other = crate::gov_authority::BAKED_GOV_ROLE_PUBS[0];
        other[0] ^= 0xff;
        let line = {
            use base64::Engine;
            let mut blob = Vec::new();
            blob.extend_from_slice(&11u32.to_be_bytes());
            blob.extend_from_slice(b"ssh-ed25519");
            blob.extend_from_slice(&32u32.to_be_bytes());
            blob.extend_from_slice(&other);
            format!(
                "ssh-ed25519 {}",
                base64::engine::general_purpose::STANDARD.encode(blob)
            )
        };
        std::fs::write(&ap, line).unwrap();
        let missing = dir.path().join("no-roster.toml");
        let err = load_baked(&missing, &missing, Some(&ap), ESCROW, None).unwrap_err();
        assert!(
            matches!(&err, RosterError::SignatureUnverified(m) if m.contains("does not encode")),
            "a foreign operator.pub must be refused at the cross-check, got {err:?}"
        );
    }

    /// A roster signed by a TEST key (the one every other test here uses) must NOT load through
    /// the production loader: production trusts only the compiled-in key.
    #[test]
    fn load_baked_refuses_a_roster_signed_by_a_non_baked_key() {
        if skip_sshsig_unavailable("baked-refusal") {
            return;
        }
        let bytes = roster_toml(7, "mrenclave-govern").into_bytes();
        let (_pubkey, sig, _d) =
            ssh_sign(&bytes, ROSTER_NAMESPACE, ROSTER_IDENTITY).expect("ssh-keygen available");
        let dir = tempfile::tempdir().unwrap();
        let rp = dir.path().join("cluster_roster.v7.toml");
        std::fs::write(&rp, &bytes).unwrap();
        assert!(
            load_baked(&rp, &sig, None, ESCROW, None).is_err(),
            "a test-key-signed roster must not verify against the baked governance key"
        );
    }

    /// Each tamper ⇒ refusal. Run only when the positive case could run (ssh-keygen present),
    /// so a skip never masquerades as a pass.
    #[test]
    fn every_tampered_or_mis_namespaced_roster_is_refused() {
        if skip_sshsig_unavailable("negative") {
            return;
        }
        let bytes = roster_toml(7, "mrenclave-govern").into_bytes();
        let (pubkey, sig, _d) =
            ssh_sign(&bytes, ROSTER_NAMESPACE, ROSTER_IDENTITY).expect("ssh-keygen available");
        let dir = tempfile::tempdir().unwrap();
        let ap = dir.path().join("operator.pub");
        std::fs::write(&ap, &pubkey).unwrap();

        // (a) a flipped roster byte: the signed bytes and the file disagree.
        let mut flipped = bytes.clone();
        flipped[0] ^= 0x01;
        let rp = dir.path().join("flipped.toml");
        std::fs::write(&rp, &flipped).unwrap();
        assert!(
            load(&rp, &sig, &ap, ESCROW, None).is_err(),
            "a flipped roster byte must be refused"
        );

        // (b) a key NOT baked (attacker's own key signs; we baked the real one).
        let bytes2 = roster_toml(8, "mrenclave-govern").into_bytes();
        if let Some((_attacker_pub, atk_sig, _d2)) =
            ssh_sign(&bytes2, ROSTER_NAMESPACE, ROSTER_IDENTITY)
        {
            let rp2 = dir.path().join("v8.toml");
            std::fs::write(&rp2, &bytes2).unwrap();
            // verify v8 (attacker-signed) against the ORIGINAL baked pub → must refuse
            assert!(
                load(&rp2, &atk_sig, &ap, ESCROW, None).is_err(),
                "a roster signed by a non-baked key must be refused"
            );
        }

        // (c) wrong namespace: sign under phoenix-roster, verify demands perp-roster.
        if let Some((ph_pub, ph_sig, _d3)) = ssh_sign(&bytes, "phoenix-roster", ROSTER_IDENTITY) {
            let rp3 = dir.path().join("ph.toml");
            std::fs::write(&rp3, &bytes).unwrap();
            let ap3 = dir.path().join("ph.pub");
            std::fs::write(&ap3, &ph_pub).unwrap();
            assert!(
                load(&rp3, &ph_sig, &ap3, ESCROW, None).is_err(),
                "a roster signed under a different namespace must be refused"
            );
        }

        // (d) empty allowed_signers (baked pub is blank).
        let apx = dir.path().join("empty.pub");
        std::fs::write(&apx, "").unwrap();
        let rp4 = dir.path().join("good.toml");
        std::fs::write(&rp4, &bytes).unwrap();
        assert!(
            load(&rp4, &sig, &apx, ESCROW, None).is_err(),
            "an empty baked key must be refused"
        );
    }

    // ---- version high-water across restarts -----------------------------------------------------

    fn hw_in(dir: &tempfile::TempDir) -> HighWater {
        HighWater::new(dir.path().join("roster_version_high_water.json"))
    }

    /// A "restart": a fresh `HighWater` over the same file, loading roster version `v`.
    fn restart_with(dir: &tempfile::TempDir, v: u64) -> Result<Roster, RosterError> {
        load_with_high_water(&hw_in(dir), ESCROW, || Ok(parse_ok(v)))
    }

    #[test]
    fn high_water_missing_file_is_a_first_load_and_records_the_version() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(hw_in(&dir).floor(ESCROW), Ok(None));
        restart_with(&dir, 7).expect("first load with no high-water must pass");
        assert_eq!(hw_in(&dir).floor(ESCROW), Ok(Some(7)));
    }

    #[test]
    fn high_water_restart_with_an_older_roster_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        restart_with(&dir, 7).unwrap();
        assert_eq!(
            restart_with(&dir, 5).unwrap_err(),
            RosterError::BelowHighWater {
                high_water: 7,
                offered: 5
            }
        );
        // the refusal does not lower the floor
        assert_eq!(hw_in(&dir).floor(ESCROW), Ok(Some(7)));
    }

    #[test]
    fn high_water_restart_with_the_same_version_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        restart_with(&dir, 7).unwrap();
        let r = restart_with(&dir, 7).expect("a restart with the same roster must load");
        assert_eq!(r.version, 7);
        assert_eq!(hw_in(&dir).floor(ESCROW), Ok(Some(7)));
    }

    #[test]
    fn high_water_newer_roster_is_accepted_and_the_floor_rises() {
        let dir = tempfile::tempdir().unwrap();
        restart_with(&dir, 7).unwrap();
        restart_with(&dir, 9).expect("a newer roster must load");
        assert_eq!(hw_in(&dir).floor(ESCROW), Ok(Some(9)));
        // and the risen floor now refuses what was accepted before
        assert!(matches!(
            restart_with(&dir, 7),
            Err(RosterError::BelowHighWater {
                high_water: 9,
                offered: 7
            })
        ));
    }

    #[test]
    fn high_water_corrupt_or_unreadable_file_fails_closed_and_is_not_reset() {
        for bad in [
            &b"not json"[..],
            &b""[..],
            &b"{\"floors\":{\"rX\":-1}}"[..],
            &b"{\"floors\":{},\"extra\":1}"[..],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("roster_version_high_water.json");
            std::fs::write(&p, bad).unwrap();
            let mut loader_ran = false;
            let res = load_with_high_water(&hw_in(&dir), ESCROW, || {
                loader_ran = true;
                Ok(parse_ok(1))
            });
            assert!(
                matches!(res, Err(RosterError::HighWater(_))),
                "corrupt high-water {bad:?} must fail closed, got {res:?}"
            );
            assert!(
                !loader_ran,
                "the roster must not even be loaded under a corrupt floor"
            );
            assert_eq!(
                std::fs::read(&p).unwrap(),
                bad,
                "a corrupt file must not be reset"
            );
        }
        // oversized
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("roster_version_high_water.json");
        let big = vec![
            b' ';
            usize::try_from(HIGH_WATER_MAX_BYTES)
                .unwrap()
                .checked_add(1)
                .unwrap()
        ];
        std::fs::write(&p, &big).unwrap();
        assert!(matches!(
            restart_with(&dir, 1),
            Err(RosterError::HighWater(_))
        ));
        // unreadable: a directory where the file should be
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("roster_version_high_water.json")).unwrap();
        assert!(matches!(
            restart_with(&dir, 1),
            Err(RosterError::HighWater(_))
        ));
    }

    #[test]
    fn high_water_failed_persist_refuses_the_roster() {
        // The floor path's parent does not exist, so the raise cannot be written: the roster
        // must not be handed out as accepted-but-unrecorded.
        let dir = tempfile::tempdir().unwrap();
        let hw = HighWater::new(dir.path().join("no-such-dir").join("hw.json"));
        assert!(matches!(
            load_with_high_water(&hw, ESCROW, || Ok(parse_ok(3))),
            Err(RosterError::HighWater(_))
        ));
    }

    #[test]
    fn high_water_is_per_cluster_escrow() {
        let dir = tempfile::tempdir().unwrap();
        restart_with(&dir, 9).unwrap();
        // a different cluster (re-genesis onto a new escrow) starts with no floor ...
        let other = "rOtherClusterEscrow0000000000000000";
        assert_eq!(hw_in(&dir).floor(other), Ok(None));
        hw_in(&dir).raise(other, 1).unwrap();
        // ... and recording it keeps the first cluster's floor
        assert_eq!(hw_in(&dir).floor(ESCROW), Ok(Some(9)));
        assert_eq!(hw_in(&dir).floor(other), Ok(Some(1)));
    }

    /// End to end with REAL SSHSIG-signed rosters: an older validly-signed roster put back after
    /// a restart is refused; the same one reloads; a newer one raises the floor.
    #[test]
    fn high_water_with_signed_rosters_refuses_a_restart_rollback() {
        if skip_sshsig_unavailable("high-water") {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("id");
        assert!(Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-N", "", "-C", ROSTER_IDENTITY, "-f"])
            .arg(&key)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success());
        let ap = key.with_extension("pub");
        // write + sign roster vN with the one operator key; returns (roster, sig)
        let signed = |v: u64| -> (std::path::PathBuf, std::path::PathBuf) {
            let rp = d.path().join(format!("cluster_roster.v{v}.toml"));
            std::fs::write(&rp, roster_toml(v, "mrenclave-govern")).unwrap();
            assert!(Command::new("ssh-keygen")
                .args(["-Y", "sign", "-n", ROSTER_NAMESPACE, "-f"])
                .arg(&key)
                .arg(&rp)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success());
            let sig = rp.with_extension("toml.sig");
            (rp, sig)
        };
        let (r5, s5) = signed(5);
        let (r7, s7) = signed(7);
        let (r9, s9) = signed(9);
        let state = tempfile::tempdir().unwrap();
        let boot = |rp: &Path, sp: &Path| {
            load_with_high_water(&hw_in(&state), ESCROW, || load(rp, sp, &ap, ESCROW, None))
        };
        // the older roster is itself validly signed — it loads on a node with no floor
        assert_eq!(load(&r5, &s5, &ap, ESCROW, None).map(|r| r.version), Ok(5));
        assert_eq!(boot(&r7, &s7).map(|r| r.version), Ok(7));
        assert_eq!(
            boot(&r5, &s5).unwrap_err(),
            RosterError::BelowHighWater {
                high_water: 7,
                offered: 5
            }
        );
        assert_eq!(boot(&r7, &s7).map(|r| r.version), Ok(7));
        assert_eq!(boot(&r9, &s9).map(|r| r.version), Ok(9));
        assert_eq!(hw_in(&state).floor(ESCROW), Ok(Some(9)));
        assert!(matches!(
            boot(&r7, &s7),
            Err(RosterError::BelowHighWater { .. })
        ));
    }

    // ---- op_thresholds ---------------------------------------------------------------------------

    fn with_thresholds(t: &[(&str, u32)]) -> Roster {
        let mut r = parse_ok(1);
        r.op_thresholds = t.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        r
    }

    #[test]
    fn op_threshold_above_one_is_refused_as_unsupported() {
        assert_eq!(
            with_thresholds(&[("membership-change", 2)]).check_invariants(ESCROW, None),
            Err(RosterError::UnsupportedThreshold {
                op: "membership-change".into(),
                threshold: 2
            })
        );
        // also when it arrives from the file
        let text = format!(
            "{}\n[op_thresholds]\n\"membership-change\" = 3\n",
            roster_toml(1, "mrenclave-govern")
        );
        assert!(matches!(
            Roster::parse(&text).unwrap().check_invariants(ESCROW, None),
            Err(RosterError::UnsupportedThreshold { threshold: 3, .. })
        ));
    }

    #[test]
    fn op_threshold_zero_is_refused() {
        assert!(matches!(
            with_thresholds(&[("membership-change", 0)]).check_invariants(ESCROW, None),
            Err(RosterError::UnsupportedThreshold { threshold: 0, .. })
        ));
    }

    #[test]
    fn op_threshold_one_or_absent_is_accepted() {
        with_thresholds(&[]).check_invariants(ESCROW, None).unwrap();
        with_thresholds(&[("membership-change", 1), ("mrenclave-govern", 1)])
            .check_invariants(ESCROW, None)
            .unwrap();
    }

    #[test]
    fn the_ssh_keygen_capability_probe_is_honest() {
        // On a box with modern OpenSSH this is Ok; if ssh-keygen is absent/old it is Err. Either
        // way it must not panic, and a present-but-unsupported build must fail CLOSED (Err).
        match probe_ssh_keygen() {
            Ok(()) => {}
            Err(RosterError::SignatureUnverified(_)) => {}
            other => panic!("probe must be Ok or a fail-closed SignatureUnverified, got {other:?}"),
        }
    }
}

#[cfg(test)]
#[path = "operator_roster_gov_tests.rs"]
mod gov_roles_tests;
