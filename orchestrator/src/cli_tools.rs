//! CLI subcommands for operator onboarding and escrow setup.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::xrpl_signer;

/// O-L3: resolve an escrow seed from either an inline CLI arg
/// (deprecated — visible to `ps`) or a file. The file mode is
/// checked on unix: if anything outside the owner has access we
/// warn loudly so operators notice during the ceremony.
///
/// Exactly one of `seed` / `seed_file` must be set; clap already
/// enforces the conflicts-with rule at parse time, but we re-check
/// here for defence in depth.
/// Resolve a seed from either an argv value or a file.
///
/// `flag` is the option's own basename ("escrow-seed", "seed"), so the messages name the
/// flags THIS caller actually has. They used to be hardcoded to the escrow spelling, and the
/// moment a second command reused this function its "one of --escrow-seed or
/// --escrow-seed-file is required" sent the operator to options that do not exist on it.
pub fn resolve_seed(seed: Option<&str>, seed_file: Option<&Path>, flag: &str) -> Result<String> {
    match (seed, seed_file) {
        (Some(s), None) => {
            warn!(
                "seed passed via --{flag} (argv); it is visible to every local user via \
                 `ps`. Use --{flag}-file for future ceremonies."
            );
            Ok(s.trim().to_string())
        }
        (None, Some(path)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let meta = std::fs::metadata(path)
                    .with_context(|| format!("cannot stat {}", path.display()))?;
                let mode = meta.mode() & 0o777;
                if mode & 0o077 != 0 {
                    warn!(
                        path = %path.display(),
                        mode = format!("{mode:o}"),
                        "seed file is not 0600. `chmod 0600` before the next ceremony."
                    );
                }
            }
            let content = std::fs::read_to_string(path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            let first = content
                .lines()
                .next()
                .ok_or_else(|| anyhow::anyhow!("seed file is empty: {}", path.display()))?
                .trim();
            if first.is_empty() {
                anyhow::bail!("seed file first line is empty: {}", path.display());
            }
            Ok(first.to_string())
        }
        (Some(_), Some(_)) => {
            anyhow::bail!("--{flag} and --{flag}-file are mutually exclusive");
        }
        (None, None) => {
            anyhow::bail!("one of --{flag} or --{flag}-file is required");
        }
    }
}

// ── XRPL binary serialization ──────────────────────────────────
//
// Minimal implementation covering SignerListSet and AccountSet.
// Reference: https://xrpl.org/serialization.html

const HASH_PREFIX_TX_SIGN: [u8; 4] = [0x53, 0x54, 0x58, 0x00]; // "STX\0"

const XRPL_ALPHABET: &[u8; 58] = b"rpshnaf39wBUDNEGHJKLM4PQRST7VWXYZ2bcdeCg65jkm8oFqi1tuvAxyz";

fn xrpl_alphabet() -> &'static bs58::Alphabet {
    static ALPHA: std::sync::OnceLock<bs58::Alphabet> = std::sync::OnceLock::new();
    ALPHA.get_or_init(|| bs58::Alphabet::new(XRPL_ALPHABET).expect("valid alphabet"))
}

fn decode_xrpl_address(address: &str) -> Result<[u8; 20]> {
    let decoded = bs58::decode(address)
        .with_alphabet(xrpl_alphabet())
        .into_vec()
        .context("invalid XRPL address encoding")?;
    if decoded.len() != 25 || decoded[0] != 0x00 {
        anyhow::bail!("invalid XRPL address: wrong length or prefix");
    }
    let mut account_id = [0u8; 20];
    account_id.copy_from_slice(&decoded[1..21]);
    Ok(account_id)
}

fn encode_field_id(type_code: u8, field_code: u8) -> Vec<u8> {
    match (type_code < 16, field_code < 16) {
        (true, true) => vec![(type_code << 4) | field_code],
        (true, false) => vec![type_code << 4, field_code],
        (false, true) => vec![field_code, type_code],
        (false, false) => vec![0, type_code, field_code],
    }
}

fn encode_vl_length(len: usize) -> Vec<u8> {
    if len <= 192 {
        vec![len as u8]
    } else {
        let adj = len - 193;
        vec![193 + (adj >> 8) as u8, (adj & 0xff) as u8]
    }
}

struct XrplField {
    type_code: u8,
    field_code: u8,
    data: Vec<u8>,
}

impl XrplField {
    fn uint16(field_code: u8, val: u16) -> Self {
        Self {
            type_code: 1,
            field_code,
            data: val.to_be_bytes().to_vec(),
        }
    }
    fn uint32(field_code: u8, val: u32) -> Self {
        Self {
            type_code: 2,
            field_code,
            data: val.to_be_bytes().to_vec(),
        }
    }
    fn amount_drops(field_code: u8, drops: u64) -> Self {
        Self {
            type_code: 6,
            field_code,
            data: (0x4000000000000000u64 | drops).to_be_bytes().to_vec(),
        }
    }
    fn blob(field_code: u8, bytes: &[u8]) -> Self {
        let mut data = encode_vl_length(bytes.len());
        data.extend_from_slice(bytes);
        Self {
            type_code: 7,
            field_code,
            data,
        }
    }
    fn account_id(field_code: u8, id: &[u8; 20]) -> Self {
        let mut data = vec![20u8];
        data.extend_from_slice(id);
        Self {
            type_code: 8,
            field_code,
            data,
        }
    }
    fn sort_key(&self) -> (u8, u8) {
        (self.type_code, self.field_code)
    }
    fn serialize(&self) -> Vec<u8> {
        let mut out = encode_field_id(self.type_code, self.field_code);
        out.extend_from_slice(&self.data);
        out
    }
}

fn serialize_signer_entries(entries: &[([u8; 20], u16)]) -> Vec<u8> {
    let mut out = encode_field_id(15, 4); // STArray SignerEntries
    for (account_id, weight) in entries {
        out.extend_from_slice(&encode_field_id(14, 11)); // STObject SignerEntry (field 11)
                                                         // Inner fields sorted: UInt16(1,3) then AccountID(8,1)
        out.extend_from_slice(&encode_field_id(1, 3)); // SignerWeight
        out.extend_from_slice(&weight.to_be_bytes());
        out.extend_from_slice(&encode_field_id(8, 1)); // Account
        out.push(20);
        out.extend_from_slice(account_id);
        out.push(0xe1); // ObjectEndMarker
    }
    out.push(0xf1); // ArrayEndMarker
    out
}

fn serialize_fields(fields: &mut [XrplField], array_suffix: Option<&[u8]>) -> Vec<u8> {
    fields.sort_by_key(|f| f.sort_key());
    let mut out = Vec::new();
    for f in fields.iter() {
        out.extend_from_slice(&f.serialize());
    }
    if let Some(suffix) = array_suffix {
        out.extend_from_slice(suffix);
    }
    out
}

fn sign_xrpl_tx(
    keypair: &XrplKeypair,
    fields: &mut Vec<XrplField>,
    array_suffix: Option<&[u8]>,
) -> Result<Vec<u8>> {
    use sha2::Digest;

    let pubkey_bytes = keypair.pubkey_bytes();
    fields.push(XrplField::blob(3, &pubkey_bytes)); // SigningPubKey

    let mut signing_data = HASH_PREFIX_TX_SIGN.to_vec();
    signing_data.extend_from_slice(&serialize_fields(fields, array_suffix));

    let sig_bytes = match &keypair.key {
        XrplSigningKey::Secp256k1(_) => {
            let hash = sha2::Sha512::digest(&signing_data);
            let hash_half: [u8; 32] = hash[..32].try_into().unwrap();
            keypair.sign_hash(&hash_half)?
        }
        XrplSigningKey::Ed25519(sk) => {
            use ed25519_dalek::Signer;
            sk.sign(&signing_data).to_bytes().to_vec()
        }
    };

    fields.push(XrplField::blob(4, &sig_bytes)); // TxnSignature
    Ok(serialize_fields(fields, array_suffix))
}

// ── node-bootstrap ───────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SignerEntry {
    name: String,
    enclave_url: String,
    address: String,
    session_key: String,
    compressed_pubkey: String,
    xrpl_address: String,
    /// 33-byte ECDH identity public key, hex-encoded uppercase, no `0x`
    /// prefix. Populated by `node-bootstrap`. Mirrors what the operator
    /// publishes on chain via `AccountSet.Domain` per
    /// `docs/multi-operator-architecture.md` §6.2.
    /// Optional for backward-compatibility with pre-Phase-2.1c entry
    /// files that lacked the field; consumers that need the ECDH pubkey
    /// must fall back to a live `AccountInfo` query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ecdh_pubkey: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GenerateResponse {
    status: String,
    address: Option<String>,
    public_key: Option<String>,
    session_key: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // JSON deserialization target; fields mirror enclave wire format
struct PoolStatusResponse {
    status: String,
    accounts: Option<Vec<PoolAccount>>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // JSON deserialization target; fields mirror enclave wire format
struct PoolAccount {
    address: String,
    is_active: bool,
}

/// Phase 2.1c-A — `node-bootstrap` subcommand. Runs locally on a single
/// node by its operator. Generates a fresh XRPL keypair inside the
/// enclave, fetches the enclave's ECDH identity public key, and
/// optionally publishes the ECDH pubkey on chain via `AccountSet.Domain`
/// per `docs/multi-operator-architecture.md` §6.2.
///
/// Single-mode: the same code path runs on testnet (typically with
/// `--faucet-url` to auto-fund the new account) and mainnet (operator
/// pre-funds their account from their own XRP holdings). Domain
/// publication is opt-in via `--publish-domain` so the keypair-only
/// flow remains usable for the orchestrator's own startup needs.
///
/// Replaces the older `operator-setup` subcommand. Output entry JSON
/// gains an `ecdh_pubkey` field; existing consumers (`config_init`,
/// `operator_add`) treat it as optional for backward compatibility.
pub async fn node_bootstrap(
    enclave_url: &str,
    name: &str,
    output: Option<&std::path::Path>,
    publish_domain: bool,
    xrpl_url: Option<&str>,
    faucet_url: Option<&str>,
) -> Result<()> {
    // O-L4: operator tooling talks to the local enclave — enforce
    // loopback and reuse the shared factory so that remains
    // true if someone repoints `--enclave-url` at an attacker host.
    crate::http_helpers::ensure_loopback_url(enclave_url)
        .context("node_bootstrap requires a loopback enclave URL (O-L4)")?;
    let http = crate::http_helpers::loopback_http_client(std::time::Duration::from_secs(30))?;

    if publish_domain && xrpl_url.is_none() {
        anyhow::bail!("--publish-domain requires --xrpl-url");
    }

    println!("Node Bootstrap");
    println!("==============");
    println!("Enclave: {enclave_url}");
    println!("Name:    {name}");
    if publish_domain {
        println!("XRPL:    {} (publishing Domain)", xrpl_url.unwrap());
        if let Some(f) = faucet_url {
            println!("Faucet:  {f}");
        }
    }
    println!();

    // Step 1: Generate a new keypair in the enclave
    println!("[1/4] Generating keypair in enclave...");
    let resp: GenerateResponse = http
        .post(format!("{enclave_url}/pool/generate"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .context("failed to reach enclave /pool/generate")?
        .json()
        .await
        .context("invalid JSON from /pool/generate")?;

    if resp.status != "success" {
        anyhow::bail!(
            "enclave /pool/generate failed: {}",
            resp.message.unwrap_or_default()
        );
    }

    let eth_address = resp.address.context("missing address in response")?;
    let uncompressed_pubkey = resp.public_key.context("missing public_key in response")?;
    let session_key = resp
        .session_key
        .context("missing session_key in response")?;

    println!("  Ethereum address: {eth_address}");
    println!("  Session key:      {session_key}");

    // Step 2: Derive XRPL address from uncompressed pubkey
    println!("\n[2/4] Deriving XRPL address...");
    let xrpl_address = xrpl_signer::pubkey_to_xrpl_address(&uncompressed_pubkey)?;

    let compressed_hex = {
        let raw = hex::decode(
            uncompressed_pubkey
                .strip_prefix("0x")
                .unwrap_or(&uncompressed_pubkey),
        )?;
        let compressed = xrpl_signer::compress_pubkey(&raw)?;
        hex::encode_upper(&compressed)
    };

    println!("  XRPL address:     {xrpl_address}");
    println!("  Compressed pubkey: {compressed_hex}");

    // Step 3: Fetch ECDH identity pubkey from the same enclave.
    println!("\n[3/4] Fetching ECDH identity pubkey...");
    let ecdh_pubkey = fetch_ecdh_pubkey(&http, enclave_url).await?;
    println!("  ECDH pubkey:      {ecdh_pubkey}");

    // Step 4 (optional): publish Domain on chain.
    if publish_domain {
        println!("\n[4/4] Publishing AccountSet.Domain on XRPL...");
        let xrpl_url = xrpl_url.unwrap();
        if let Some(f) = faucet_url {
            faucet_fund(f, &xrpl_address).await?;
        }
        let signing_pubkey =
            hex::decode(&compressed_hex).context("invalid compressed_pubkey hex")?;
        let tx_hash = submit_domain_account_set(
            xrpl_url,
            enclave_url,
            &eth_address,
            &session_key,
            &xrpl_address,
            &signing_pubkey,
            &ecdh_pubkey,
        )
        .await?;
        println!("  TX hash: {tx_hash}");
    } else {
        println!("\n[4/4] Skipped Domain publish (no --publish-domain)");
    }

    // Step 5: Output signer entry
    let entry = SignerEntry {
        name: name.to_string(),
        enclave_url: enclave_url.to_string(),
        address: eth_address,
        session_key,
        compressed_pubkey: compressed_hex,
        xrpl_address: xrpl_address.clone(),
        ecdh_pubkey: Some(ecdh_pubkey),
    };

    let json = serde_json::to_string_pretty(&entry)?;

    println!("\nSigner entry:");
    println!("{json}");

    if let Some(path) = output {
        std::fs::write(path, &json)
            .with_context(|| format!("failed to write {}", path.display()))?;
        println!("\nWritten to {}", path.display());
    }

    println!("\nNext steps:");
    println!("  1. Add this entry to signers_config.json");
    if !publish_domain {
        println!("  2. Re-run with --publish-domain --xrpl-url <url> once the account is funded,");
        println!("     OR submit the AccountSet.Domain transaction by other means.");
    }
    println!("  3. Verify on XRPL explorer: https://testnet.xrpl.org/accounts/{xrpl_address}");

    Ok(())
}

/// Fetches the enclave's ECDH identity public key. The enclave returns
/// `{pubkey: "0x<33-byte hex>"}` per `/v1/pool/ecdh/pubkey`.
async fn fetch_ecdh_pubkey(http: &reqwest::Client, enclave_url: &str) -> Result<String> {
    let resp: serde_json::Value = http
        .get(format!("{enclave_url}/pool/ecdh/pubkey"))
        .send()
        .await
        .context("failed to reach /pool/ecdh/pubkey")?
        .json()
        .await
        .context("invalid JSON from /pool/ecdh/pubkey")?;
    let pk = resp["pubkey"]
        .as_str()
        .context("missing pubkey field on /pool/ecdh/pubkey response")?;
    // Use removeprefix-equivalent: strip exactly "0x" if present, do NOT
    // use lstrip("0x") which strips any combination of {0,x} chars and
    // silently corrupts pubkeys that happen to start with `0` after the
    // prefix. See `feedback_dkg_cross_machine_bug.md` foot-gun #1.
    let trimmed = pk.strip_prefix("0x").unwrap_or(pk).to_uppercase();
    if trimmed.len() != 66 {
        anyhow::bail!(
            "ECDH pubkey has unexpected length: got {} hex chars, expected 66 (33 bytes)",
            trimmed.len()
        );
    }
    Ok(trimmed)
}

/// Faucet-fund an XRPL account on networks that have a faucet (testnet,
/// devnet). On mainnet there is no faucet — operators fund their own
/// accounts via other means and skip this call by omitting --faucet-url.
async fn faucet_fund(faucet_url: &str, address: &str) -> Result<()> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let resp = http
        .post(faucet_url)
        .json(&serde_json::json!({ "destination": address }))
        .send()
        .await
        .with_context(|| format!("faucet request to {faucet_url} failed"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("faucet returned HTTP {status}: {body}");
    }
    println!("  faucet OK ({status})");
    // Faucet-funded accounts take a few ledgers to validate. Wait a bit
    // before submitting AccountSet, otherwise we can race ahead and get
    // `actNotFound`.
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    Ok(())
}

/// Builds an AccountSet transaction setting `Domain` to the structured
/// value `xperp-ecdh-v1:<33-byte-pubkey-hex>` (per
/// `docs/multi-operator-architecture.md` §3.3), signs it via the
/// operator's enclave-bound key, and submits via XRPL JSON-RPC.
/// Returns the on-chain tx hash.
async fn submit_domain_account_set(
    xrpl_url: &str,
    enclave_url: &str,
    eth_address: &str,
    session_key: &str,
    xrpl_address: &str,
    signing_pubkey: &[u8],
    ecdh_pubkey_hex: &str,
) -> Result<String> {
    if signing_pubkey.len() != 33 {
        anyhow::bail!(
            "signing_pubkey must be 33-byte compressed secp256k1, got {} bytes",
            signing_pubkey.len()
        );
    }

    let domain_value = encode_domain_v1(ecdh_pubkey_hex);
    let domain_bytes = domain_value.as_bytes();
    if domain_bytes.len() > 256 {
        anyhow::bail!("Domain payload exceeds XRPL's 256-byte limit");
    }

    let account_id = decode_xrpl_address(xrpl_address)?;

    // Account must exist on chain — read its current Sequence.
    let account_info = fetch_account_info(xrpl_url, xrpl_address).await?;
    let sequence = account_info.sequence;

    // Build canonical AccountSet fields. Field codes per XRPL spec:
    //   TransactionType = 2 (UInt16),  AccountSet = 3
    //   Sequence        = 4 (UInt32)
    //   Fee             = 8 (Amount drops)
    //   Domain          = 7 (Blob)
    //   Account         = 1 (AccountID)
    //   SigningPubKey   = 3 (Blob)
    //   TxnSignature    = 4 (Blob)
    // LastLedgerSequence is REQUIRED by the enclave's typed route, not optional:
    // Sequence alone makes a signed blob one-time, but with no ledger bound a
    // signed-and-unsubmitted AccountSet stays valid indefinitely.
    let validated = crate::unl_policy::own_validated_ledger(xrpl_url)
        .await
        .context("reading the validated ledger for LastLedgerSequence")?;
    let last_ledger = validated
        .checked_add(LAST_LEDGER_WINDOW)
        .context("LastLedgerSequence overflow")?;
    let last_ledger_u32 =
        u32::try_from(last_ledger).context("LastLedgerSequence exceeds the XRPL 32-bit field")?;

    let mut fields = vec![
        XrplField::uint16(2, 3),
        XrplField::uint32(4, sequence),
        XrplField::uint32(27, last_ledger_u32),
        XrplField::amount_drops(8, ACCOUNTSET_FEE_DROPS),
        XrplField::blob(7, domain_bytes),
        XrplField::account_id(1, &account_id),
        XrplField::blob(3, signing_pubkey),
    ];

    // Serialize the blob WITHOUT TxnSignature and hand THAT to the enclave. The
    // enclave re-derives the signing hash itself under STX\0 — no host-supplied
    // hash reaches a signing primitive, which is the property `no_bare_sign`
    // exists to protect, and the reason the bare `/pool/sign` route refuses.
    fields.sort_by_key(|f| f.sort_key());
    let mut unsigned_blob = Vec::new();
    for f in &fields {
        unsigned_blob.extend_from_slice(&f.serialize());
    }
    let sig_der =
        sign_accountset_via_enclave(enclave_url, eth_address, session_key, &unsigned_blob).await?;

    // Append TxnSignature, re-serialize, submit.
    fields.push(XrplField::blob(4, &sig_der));
    fields.sort_by_key(|f| f.sort_key());
    let mut blob = Vec::new();
    for f in &fields {
        blob.extend_from_slice(&f.serialize());
    }

    let result = submit_tx_blob(xrpl_url, &blob).await?;
    let engine = result["result"]["engine_result"]
        .as_str()
        .unwrap_or("unknown");
    if !engine.starts_with("tes") {
        anyhow::bail!("AccountSet failed: engine_result={engine}: {result}");
    }
    let hash = result["result"]["tx_json"]["hash"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();
    Ok(hash)
}

/// Encodes the Domain field per `docs/multi-operator-architecture.md`
/// §3.3: ASCII `xperp-ecdh-v1:` + lowercase hex of the 33-byte ECDH
/// public key. The result is intended to be stored as raw bytes in the
/// XRPL `Domain` field (which the ledger treats as opaque hex of up to
/// 256 bytes). The format is the runtime discovery contract — peers
/// query each operator's `AccountInfo`, parse `Domain`, strip the
/// prefix, and hex-decode 33 bytes.
fn encode_domain_v1(ecdh_pubkey_hex: &str) -> String {
    format!("xperp-ecdh-v1:{}", ecdh_pubkey_hex.to_lowercase())
}

/// Reverse of `encode_domain_v1`. Used by `node-config-apply` (Phase
/// 2.1c-C) and any other consumer that learns peer ECDH pubkeys via
/// XRPL `AccountInfo`. Bails on prefix mismatch or wrong-length hex.
#[allow(dead_code)]
pub fn decode_domain_v1(domain_bytes: &[u8]) -> Result<[u8; 33]> {
    let s = std::str::from_utf8(domain_bytes).context("Domain is not UTF-8")?;
    let hex_part = s
        .strip_prefix("xperp-ecdh-v1:")
        .context("Domain missing 'xperp-ecdh-v1:' prefix")?;
    let bytes = hex::decode(hex_part).context("Domain hex part failed to decode")?;
    if bytes.len() != 33 {
        anyhow::bail!(
            "Domain ECDH pubkey has wrong length: got {} bytes, expected 33",
            bytes.len()
        );
    }
    let mut out = [0u8; 33];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Asks the operator's enclave to ECDSA-sign a 32-byte hash with the
/// account-bound key, returns the DER-encoded signature.
/// Window, in ledgers, that a published Domain transaction stays valid for.
/// ~4s per ledger, so 40 is a couple of minutes — long enough for submission and
/// short enough that an unsubmitted blob expires rather than lingering.
const LAST_LEDGER_WINDOW: u64 = 40;
/// Must stay at or below the enclave's compiled XRPL_ACCOUNTSET_MAX_FEE_DROPS.
const ACCOUNTSET_FEE_DROPS: u64 = 12;
/// Read-back polling: XRPL validates in ~4s, so a handful of tries covers a normal
/// landing without masking a transaction that never did.
const VERIFY_ATTEMPTS: u64 = 8;
const VERIFY_INTERVAL_SECS: u64 = 5;

/// Sign an AccountSet(Domain) through the enclave's TYPED route.
///
/// The bare `/pool/sign` route refuses every key this enclave generates
/// (`no_bare_sign`), which is why publishing was inoperable. This route hands
/// over the transaction BLOB; the enclave parses it under its allowlist, checks
/// the Domain against its own live ECDH identity, re-derives the hash and signs.
async fn sign_accountset_via_enclave(
    enclave_url: &str,
    eth_address: &str,
    session_key: &str,
    tx_blob: &[u8],
) -> Result<Vec<u8>> {
    let http = crate::http_helpers::loopback_http_client(std::time::Duration::from_secs(30))?;
    let resp = http
        .post(format!("{enclave_url}/pool/sign/accountset-domain"))
        .json(&serde_json::json!({
            "from": eth_address,
            "session_key": session_key,
            "tx_blob": hex::encode(tx_blob),
        }))
        .send()
        .await
        .context("/pool/sign/accountset-domain failed")?;
    // The enclave answers a refusal as a civetweb banner followed by the JSON
    // body, so parsing straight to JSON reports a decode error instead of the
    // enclave's own message. Read the text and surface what it actually said.
    let status = resp.status();
    let text = resp
        .text()
        .await
        .context("reading /pool/sign/accountset-domain response")?;
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches(|c| c != '{'))
        .with_context(|| format!("enclave replied HTTP {status}: {}", text.trim()))?;
    if v["status"].as_str() != Some("success") {
        anyhow::bail!(
            "enclave refused to sign the AccountSet: {}",
            v["message"].as_str().unwrap_or("(no message)")
        );
    }
    let r_hex = v["signature"]["r"]
        .as_str()
        .context("signature.r missing")?;
    let s_hex = v["signature"]["s"]
        .as_str()
        .context("signature.s missing")?;
    let r = hex::decode(r_hex.trim_start_matches("0x")).context("signature.r is not hex")?;
    let s = hex::decode(s_hex.trim_start_matches("0x")).context("signature.s is not hex")?;
    Ok(crate::xrpl_signer::der_encode_signature(&r, &s))
}

/// Minimal `account_info` query — returns the next sequence number we
/// must use. Reused by submit_domain_account_set.
struct AccountInfo {
    sequence: u32,
}

async fn fetch_account_info(xrpl_url: &str, xrpl_address: &str) -> Result<AccountInfo> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let body = serde_json::json!({
        "method": "account_info",
        "params": [{
            "account": xrpl_address,
            "ledger_index": "validated",
        }],
    });
    let resp: serde_json::Value = http
        .post(xrpl_url)
        .json(&body)
        .send()
        .await
        .context("account_info request failed")?
        .json()
        .await
        .context("invalid JSON from account_info")?;
    let result = &resp["result"];
    if let Some(err) = result["error"].as_str() {
        anyhow::bail!("account_info error: {err}");
    }
    let sequence = result["account_data"]["Sequence"]
        .as_u64()
        .context("account_info missing account_data.Sequence — is the account funded?")?
        as u32;
    Ok(AccountInfo { sequence })
}

// ── escrow-setup ────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct EscrowSignersConfig {
    signers: Vec<EscrowSigner>,
    quorum: u32,
}

#[derive(Debug, Deserialize)]
struct EscrowSigner {
    name: String,
    xrpl_address: String,
    #[allow(dead_code)]
    compressed_pubkey: Option<String>,
}

pub async fn escrow_setup(
    xrpl_url: &str,
    signers_config_path: &std::path::Path,
    escrow_seed: &str,
    escrow_address_override: Option<&str>,
    disable_master: bool,
) -> Result<()> {
    let config_data = std::fs::read_to_string(signers_config_path)
        .with_context(|| format!("cannot read {}", signers_config_path.display()))?;
    let config: EscrowSignersConfig =
        serde_json::from_str(&config_data).context("invalid signers config JSON")?;

    println!("Escrow Setup");
    println!("============");
    println!("XRPL:    {xrpl_url}");
    println!("Config:  {}", signers_config_path.display());
    println!("Quorum:  {}", config.quorum);
    println!("Signers: {}", config.signers.len());
    for s in &config.signers {
        println!("  {} → {}", s.name, s.xrpl_address);
    }
    println!();

    let http = reqwest::Client::new();

    // Step 1: Derive keypair from seed
    println!("[1/4] Resolving escrow keypair...");
    let keypair = derive_keypair_from_seed(escrow_seed)?;
    let escrow_address = if let Some(addr) = escrow_address_override {
        println!("  Using provided address: {addr}");
        addr.to_string()
    } else {
        println!("  Derived from seed: {}", keypair.address);
        keypair.address.clone()
    };
    let account_id = decode_xrpl_address(&escrow_address)?;

    // Step 2: Check account exists + get sequence
    println!("\n[2/4] Checking account on XRPL...");
    let account_info: serde_json::Value = http
        .post(xrpl_url)
        .json(&serde_json::json!({
            "method": "account_info",
            "params": [{"account": escrow_address}]
        }))
        .send()
        .await?
        .json()
        .await?;

    let balance = account_info["result"]["account_data"]["Balance"]
        .as_str()
        .unwrap_or("0");
    let sequence = account_info["result"]["account_data"]["Sequence"]
        .as_u64()
        .context("account not found on XRPL — fund it first")?;

    println!(
        "  Balance: {} XRP, Sequence: {}",
        balance.parse::<u64>().unwrap_or(0) as f64 / 1_000_000.0,
        sequence
    );

    // Step 3: Submit SignerListSet (locally signed)
    println!("\n[3/4] Submitting SignerListSet...");
    let signer_entries_bin: Vec<([u8; 20], u16)> = config
        .signers
        .iter()
        .map(|s| Ok((decode_xrpl_address(&s.xrpl_address)?, 1u16)))
        .collect::<Result<Vec<_>>>()?;
    let signer_entries_suffix = serialize_signer_entries(&signer_entries_bin);

    let mut sls_fields = vec![
        XrplField::uint16(2, 12),              // TransactionType = SignerListSet
        XrplField::uint32(4, sequence as u32), // Sequence
        XrplField::uint32(35, config.quorum),  // SignerQuorum
        XrplField::amount_drops(8, 12),        // Fee = 12 drops
        XrplField::account_id(1, &account_id), // Account
    ];

    let sls_blob = sign_xrpl_tx(&keypair, &mut sls_fields, Some(&signer_entries_suffix))?;

    let sls_result = submit_tx_blob(xrpl_url, &sls_blob).await?;
    let sls_status = sls_result["result"]["engine_result"]
        .as_str()
        .unwrap_or("unknown");
    let sls_hash = sls_result["result"]["tx_json"]["hash"]
        .as_str()
        .unwrap_or("unknown");
    println!("  Status: {sls_status}");
    println!("  TX: {sls_hash}");

    if !sls_status.starts_with("tes") {
        anyhow::bail!("SignerListSet failed: {sls_status}");
    }

    // Step 4: Disable master key
    if disable_master {
        println!("\n[4/4] Disabling master key (AccountSet asfDisableMaster)...");
        let mut acset_fields = vec![
            XrplField::uint16(2, 3),                     // TransactionType = AccountSet
            XrplField::uint32(4, (sequence + 1) as u32), // Sequence (next)
            XrplField::uint32(33, 4),                    // SetFlag = asfDisableMaster
            XrplField::amount_drops(8, 12),              // Fee = 12 drops
            XrplField::account_id(1, &account_id),       // Account
        ];

        let acset_blob = sign_xrpl_tx(&keypair, &mut acset_fields, None)?;

        let acset_result = submit_tx_blob(xrpl_url, &acset_blob).await?;
        let acset_status = acset_result["result"]["engine_result"]
            .as_str()
            .unwrap_or("unknown");
        println!("  Status: {acset_status}");

        if !acset_status.starts_with("tes") {
            anyhow::bail!("AccountSet failed: {acset_status}");
        }
    } else {
        println!("\n[4/4] Skipping master key disable (use --disable-master to enable)");
    }

    // Verify
    println!("\n✓ Escrow setup complete!");
    println!("  Address: {escrow_address}");
    println!("  Explorer: https://testnet.xrpl.org/accounts/{escrow_address}");
    println!("\nNext: start orchestrators with --escrow-address {escrow_address} --signers-config <path>");

    Ok(())
}

/// Phase 2.1c-B — `escrow-init` subcommand. The genesis ceremony for a
/// fresh cluster: founder generates a brand-new XRPL escrow account,
/// optionally faucet-funds it, registers the agreed operator addresses
/// as a SignerList, and immediately disables the master key. Replaces
/// `orchestrator/scripts/setup_testnet_escrow.py`.
///
/// Single-mode: `--faucet-url` is the only network-specific input.
/// Testnet operators provide it for auto-funding; mainnet operators
/// omit it and pre-fund the account from their own XRP holdings before
/// running this subcommand. The same code path runs in both cases.
///
/// Per `docs/multi-operator-architecture.md` §6.4, after master is
/// disabled the founder has no on-going authority over the escrow —
/// every future change goes through current-quorum multisig. The
/// founder's seed file is preserved at the canonical path as proof of
/// provenance, but post-disable it has no operational power.
pub async fn escrow_init(
    xrpl_url: &str,
    signers: &[(String, String)],
    quorum: u32,
    seed_file: &Path,
    faucet_url: Option<&str>,
) -> Result<()> {
    if seed_file.exists() {
        anyhow::bail!(
            "seed file already exists at {} — refusing to overwrite. \
             Move it aside (e.g. add a .prev-<TS> suffix) before re-running.",
            seed_file.display()
        );
    }
    validate_escrow_init_args(signers, quorum)?;

    println!("Escrow Init");
    println!("===========");
    println!("XRPL:    {xrpl_url}");
    if let Some(f) = faucet_url {
        println!("Faucet:  {f}");
    } else {
        println!("Faucet:  (none — escrow account must be pre-funded)");
    }
    println!("Quorum:  {quorum}-of-{}", signers.len());
    for (name, addr) in signers {
        println!("  {name} → {addr}");
    }
    println!();

    // Step 1: generate fresh secp256k1 family seed.
    println!("[1/5] Generating fresh secp256k1 escrow keypair...");
    let seed = generate_secp256k1_family_seed();
    let keypair = derive_keypair_from_seed(&seed)?;
    let escrow_address = keypair.address.clone();
    let account_id = decode_xrpl_address(&escrow_address)?;
    println!("  Address: {escrow_address}");
    println!("  Seed:    (not echoed — will be persisted to seed-file in step 5)");

    // Step 2: fund (faucet if URL given, otherwise verify pre-funded).
    if let Some(f) = faucet_url {
        println!("\n[2/5] Faucet-funding {escrow_address}...");
        faucet_fund(f, &escrow_address).await?;
    } else {
        println!("\n[2/5] Verifying account is pre-funded...");
    }

    // Step 3: read sequence (also confirms the account exists on chain).
    println!("\n[3/5] Reading account state...");
    let info = fetch_account_info(xrpl_url, &escrow_address).await?;
    let sequence = info.sequence;
    println!("  Sequence: {sequence}");

    // Step 4a: submit SignerListSet.
    println!(
        "\n[4/5] Submitting SignerListSet ({}-of-{})...",
        quorum,
        signers.len()
    );
    let signer_entries_bin: Vec<([u8; 20], u16)> = signers
        .iter()
        .map(|(_, addr)| Ok((decode_xrpl_address(addr)?, 1u16)))
        .collect::<Result<Vec<_>>>()?;
    let signer_entries_suffix = serialize_signer_entries(&signer_entries_bin);
    let mut sls_fields = vec![
        XrplField::uint16(2, 12),
        XrplField::uint32(4, sequence),
        XrplField::uint32(35, quorum),
        XrplField::amount_drops(8, 12),
        XrplField::account_id(1, &account_id),
    ];
    let sls_blob = sign_xrpl_tx(&keypair, &mut sls_fields, Some(&signer_entries_suffix))?;
    let sls_result = submit_tx_blob(xrpl_url, &sls_blob).await?;
    let sls_status = sls_result["result"]["engine_result"]
        .as_str()
        .unwrap_or("unknown");
    let sls_hash = sls_result["result"]["tx_json"]["hash"]
        .as_str()
        .unwrap_or("unknown");
    println!("  Status: {sls_status}");
    println!("  TX:     {sls_hash}");
    if !sls_status.starts_with("tes") {
        anyhow::bail!("SignerListSet failed: {sls_status}: {sls_result}");
    }

    // Wait one ledger before submitting AccountSet so the new sequence
    // is observable (avoids transient `terPRE_SEQ` retries).
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;

    // Step 4b: submit AccountSet asfDisableMaster.
    println!("\n[5/5] Submitting AccountSet asfDisableMaster...");
    let mut acset_fields = vec![
        XrplField::uint16(2, 3),
        XrplField::uint32(4, sequence + 1),
        XrplField::uint32(33, 4), // asfDisableMaster
        XrplField::amount_drops(8, 12),
        XrplField::account_id(1, &account_id),
    ];
    let acset_blob = sign_xrpl_tx(&keypair, &mut acset_fields, None)?;
    let acset_result = submit_tx_blob(xrpl_url, &acset_blob).await?;
    let acset_status = acset_result["result"]["engine_result"]
        .as_str()
        .unwrap_or("unknown");
    let acset_hash = acset_result["result"]["tx_json"]["hash"]
        .as_str()
        .unwrap_or("unknown");
    println!("  Status: {acset_status}");
    println!("  TX:     {acset_hash}");
    if !acset_status.starts_with("tes") {
        anyhow::bail!("AccountSet asfDisableMaster failed: {acset_status}: {acset_result}");
    }

    // Step 5: persist seed to canonical path.
    if let Some(parent) = seed_file.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot mkdir -p {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let signers_json: Vec<serde_json::Value> = signers
        .iter()
        .map(|(name, addr)| serde_json::json!({"name": name, "xrpl_address": addr}))
        .collect();
    let seed_json = serde_json::json!({
        "escrow_address": escrow_address,
        "escrow_seed": seed,
        "quorum": quorum,
        "signers": signers_json,
        "signer_list_set_tx_hash": sls_hash,
        "disable_master_tx_hash": acset_hash,
    });
    std::fs::write(seed_file, serde_json::to_string_pretty(&seed_json)?)
        .with_context(|| format!("cannot write {}", seed_file.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(seed_file, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("cannot chmod 0600 {}", seed_file.display()))?;
    }

    println!();
    println!("============================================================");
    println!("ESCROW_ADDRESS={escrow_address}");
    println!("SEED_FILE={}", seed_file.display());
    println!("Explorer: https://testnet.xrpl.org/accounts/{escrow_address}");
    println!();
    println!("Master key disabled. All future escrow changes require");
    println!(
        "{quorum}-of-{} multisig signed by current operators.",
        signers.len()
    );

    Ok(())
}

/// Phase 2.1c-C — `node-config-apply` subcommand. Runs locally on a
/// single node by its operator. Discovers the cluster roster from the
/// on-chain SignerList of the escrow account: for each member, queries
/// `AccountInfo`, parses `Domain` via `decode_domain_v1` to extract the
/// ECDH public key, builds a `signers_config.json` with `local_signer`
/// set to this node's entry. The discovered roster only carries
/// `xrpl_address` + `ecdh_pubkey` per peer — fields that depend on
/// per-operator credentials (`enclave_url`, `address`, `session_key`,
/// `compressed_pubkey`) are empty for non-local entries because they
/// are not knowable from on-chain. The local entry is fully populated
/// from `--node-entry` (the file emitted by `node-bootstrap`).
///
/// Per `docs/multi-operator-architecture.md` §6.5: each operator runs
/// this on their own node after the founder publishes the escrow
/// address. The orchestrator daemon then boots, joins libp2p, and does
/// any cross-operator coordination (e.g., FROST signing) over the mesh
/// — direct HTTP-to-peer-enclave is not used. The empty credential
/// fields on non-local entries are intentional: anything that tries to
/// use them today (the legacy testnet `withdrawal.rs` HTTP-to-each-
/// signer flow) will fail loudly until the libp2p signing coordinator
/// lands in a follow-up wedge.
pub async fn node_config_apply(
    xrpl_url: &str,
    escrow_address: &str,
    node_entry_path: &Path,
    output: &Path,
) -> Result<()> {
    println!("Node Config Apply");
    println!("=================");
    println!("XRPL:    {xrpl_url}");
    println!("Escrow:  {escrow_address}");
    println!("Entry:   {}", node_entry_path.display());
    println!("Output:  {}", output.display());
    println!();

    // 1. Read this node's identity. Either shape: a bare entry file, or a
    //    `signers_config.json` whose `local_signer` holds it. Same reason as
    //    `publish-domain` — on a live node the entry files are leftovers from
    //    earlier rounds and none of them matches the address currently on the
    //    SignerList. Fixed there first and not here, which is why this command
    //    still refused after that change: a class is not fixed until every member
    //    is checked.
    let local_data = std::fs::read_to_string(node_entry_path)
        .with_context(|| format!("cannot read {}", node_entry_path.display()))?;
    let local = load_local_signer(&local_data).with_context(|| {
        format!(
            "reading this node's identity from {}",
            node_entry_path.display()
        )
    })?;
    println!("[1/4] Loaded local entry");
    println!("  xrpl_address: {}", local.xrpl_address);
    if local.ecdh_pubkey.is_none() {
        anyhow::bail!(
            "local entry {} is missing `ecdh_pubkey` — re-run `node-bootstrap` to regenerate it",
            node_entry_path.display()
        );
    }

    // 2. Query SignerList from on-chain.
    println!("\n[2/4] Querying on-chain SignerList...");
    let (signer_addresses, quorum) = fetch_signer_list(xrpl_url, escrow_address).await?;
    println!("  Quorum: {} of {}", quorum, signer_addresses.len());
    for a in &signer_addresses {
        println!("    {a}");
    }

    // 3. For each signer, fetch AccountInfo + decode Domain → ECDH pubkey.
    println!("\n[3/4] Discovering ECDH pubkeys from each operator's Domain field...");
    let mut roster: Vec<SignerEntry> = Vec::with_capacity(signer_addresses.len());
    let mut local_seen = false;
    let mut local_chain_pubkey: Option<String> = None;
    for addr in &signer_addresses {
        let pubkey = fetch_domain_ecdh_pubkey(xrpl_url, addr).await?;
        let pubkey_hex = hex::encode_upper(pubkey);
        println!("  {addr}");
        println!("    ecdh_pubkey: {pubkey_hex}");

        if addr == &local.xrpl_address {
            // Keep what the CHAIN says about us — §3b proves it still matches the
            // key this enclave actually holds before any roster is written.
            local_chain_pubkey = Some(pubkey_hex.clone());
            roster.push(local.clone());
            local_seen = true;
        } else {
            roster.push(SignerEntry {
                name: format!("operator-{}", &addr[..addr.len().min(8)]),
                enclave_url: String::new(),
                address: String::new(),
                session_key: String::new(),
                compressed_pubkey: String::new(),
                xrpl_address: addr.clone(),
                ecdh_pubkey: Some(pubkey_hex),
            });
        }
    }
    if !local_seen {
        anyhow::bail!(
            "local node entry's xrpl_address {} is not on the on-chain SignerList — \
             this node is not a registered cluster member yet, or the founder used a \
             different address. Verify with `escrow-init` output.",
            local.xrpl_address
        );
    }

    // 3b. Prove this node's own on-chain record is not stale before writing a roster.
    //
    // `AccountSet.Domain` is not a decorative claim: this very function is how every
    // operator discovers everyone else's ECDH key, and it runs after every node-local
    // deploy (Phase 2.1c-C). `ecdh/rotate` changes the key inside the enclave and
    // re-publishes nothing, so a rotated node keeps advertising a retired key on chain
    // and the next deploy writes that retired key into every peer's roster.
    //
    // Each node can only prove the mirror it owns, so that is what it checks — and
    // because all three run this, the cluster is covered. Comparing the chain against
    // the local ENTRY FILE would be the check that cannot fire: rotation updates
    // neither, so they agree precisely when both are wrong. The live enclave is the
    // only witness worth asking.
    println!("\n[3b/4] Verifying this node's on-chain ECDH record against its live enclave...");
    let chain_pubkey = local_chain_pubkey
        .as_deref()
        .context("internal: local signer matched the SignerList but its Domain was not captured")?;
    // O-L4: the entry file is operator-supplied, so the URL this check trusts must be
    // proven loopback rather than assumed — otherwise a doctored entry points the
    // verification at a host that will happily agree with the chain.
    crate::http_helpers::ensure_loopback_url(&local.enclave_url)
        .context("node-config-apply verifies against the LOCAL enclave (O-L4)")?;
    let http = crate::http_helpers::loopback_http_client(std::time::Duration::from_secs(15))?;
    let live_pubkey = fetch_ecdh_pubkey(&http, &local.enclave_url)
        .await
        .context("cannot reach the local enclave to verify the published ECDH identity")?;
    ensure_ecdh_identity_agrees(
        &live_pubkey,
        chain_pubkey,
        local.ecdh_pubkey.as_deref().unwrap_or_default(),
        &local.xrpl_address,
    )?;
    println!("  live enclave matches the on-chain record");

    // 4. Write the merged signers_config.json.
    println!("\n[4/4] Writing {}", output.display());
    let config = FullSignersConfig {
        escrow_address: escrow_address.to_string(),
        escrow_seed: String::new(),
        quorum,
        signer_list_set_tx_hash: String::new(),
        signers: roster,
        local_signer: Some(local),
    };
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot mkdir -p {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(&config)?;
    std::fs::write(output, &json)
        .with_context(|| format!("failed to write {}", output.display()))?;

    println!();
    println!(
        "✓ Wrote signers_config.json with {} roster entries",
        config.signers.len()
    );
    println!();
    println!("Next: restart the local orchestrator service so it picks up");
    println!("the new config. (Operator action — `sudo systemctl restart");
    println!("perp-dex-orchestrator` on this node only.)");
    Ok(())
}

/// Fetches the SignerList for an XRPL account via `account_objects`.
/// Returns `(signer_addresses_in_on-chain-order, quorum)`. Bails if the
/// account has no SignerList (unconfigured escrow).
async fn fetch_signer_list(xrpl_url: &str, account: &str) -> Result<(Vec<String>, u32)> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let body = serde_json::json!({
        "method": "account_objects",
        "params": [{
            "account": account,
            "type": "signer_list",
            "ledger_index": "validated",
        }],
    });
    let resp: serde_json::Value = http
        .post(xrpl_url)
        .json(&body)
        .send()
        .await
        .context("account_objects request failed")?
        .json()
        .await
        .context("invalid JSON from account_objects")?;
    parse_signer_list_response(&resp)
        .with_context(|| format!("failed to extract SignerList for {account}"))
}

fn parse_signer_list_response(resp: &serde_json::Value) -> Result<(Vec<String>, u32)> {
    let result = &resp["result"];
    if let Some(err) = result["error"].as_str() {
        anyhow::bail!("account_objects error: {err}");
    }
    let objects = result["account_objects"]
        .as_array()
        .context("account_objects.account_objects missing")?;
    let entry = objects
        .iter()
        .find(|o| o["LedgerEntryType"].as_str() == Some("SignerList"))
        .context("account has no SignerList — escrow not configured yet")?;
    let quorum = entry["SignerQuorum"]
        .as_u64()
        .context("SignerList missing SignerQuorum")? as u32;
    let signer_entries = entry["SignerEntries"]
        .as_array()
        .context("SignerList missing SignerEntries")?;
    let mut addresses = Vec::with_capacity(signer_entries.len());
    for se in signer_entries {
        let acct = se["SignerEntry"]["Account"]
            .as_str()
            .context("SignerEntry missing Account")?;
        addresses.push(acct.to_string());
    }
    Ok((addresses, quorum))
}

/// Fetches an account's `Domain` field via `account_info` and decodes
/// it to a 33-byte ECDH pubkey using `decode_domain_v1`. Bails if the
/// account has no Domain or it is malformed.
async fn fetch_domain_ecdh_pubkey(xrpl_url: &str, account: &str) -> Result<[u8; 33]> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let body = serde_json::json!({
        "method": "account_info",
        "params": [{
            "account": account,
            "ledger_index": "validated",
        }],
    });
    let resp: serde_json::Value = http
        .post(xrpl_url)
        .json(&body)
        .send()
        .await
        .context("account_info request failed")?
        .json()
        .await
        .context("invalid JSON from account_info")?;
    parse_domain_from_account_info(&resp)
        .with_context(|| format!("failed to extract Domain for {account}"))
}

/// Publish (or RE-publish) this node's ECDH identity to `AccountSet.Domain` for an
/// account that ALREADY EXISTS.
///
/// `node-bootstrap --publish-domain` cannot do this: its first step is
/// `POST /pool/generate`, so it publishes for a brand-new key. That made the record
/// settable only at birth — the same shape as a Safe whose owners can only be chosen
/// at creation — and it is why a key rotation had no way to correct the chain.
///
/// Publishes what the ENCLAVE holds right now, read live, never what the entry file
/// records: the file is not authoritative and a rotation does not update it either.
///
/// Confirms by reading the record back off the ledger before reporting success. A
/// submitted transaction is a request; the published record is the result.
pub async fn publish_domain(
    enclave_url: &str,
    node_entry_path: &Path,
    xrpl_url: &str,
    faucet_url: Option<&str>,
) -> Result<()> {
    println!("Publish Domain");
    println!("==============");

    // O-L4: operator tooling talks to the LOCAL enclave. The entry file is
    // operator-supplied, but this URL is a flag, and the same rule applies.
    crate::http_helpers::ensure_loopback_url(enclave_url)
        .context("publish-domain signs with the LOCAL enclave (O-L4)")?;
    let http = crate::http_helpers::loopback_http_client(std::time::Duration::from_secs(30))?;

    let local_data = std::fs::read_to_string(node_entry_path)
        .with_context(|| format!("cannot read {}", node_entry_path.display()))?;
    let local = load_local_signer(&local_data).with_context(|| {
        format!(
            "reading this node's identity from {}",
            node_entry_path.display()
        )
    })?;
    println!("  xrpl_address: {}", local.xrpl_address);

    // The live enclave, not the file — see the doc comment.
    let live_ecdh = fetch_ecdh_pubkey(&http, enclave_url)
        .await
        .context("cannot reach the local enclave for its current ECDH identity")?;
    println!("  ecdh (live):  {live_ecdh}");
    match local.ecdh_pubkey.as_deref() {
        Some(e)
            if e.trim_start_matches("0x")
                .eq_ignore_ascii_case(live_ecdh.trim_start_matches("0x")) => {}
        Some(e) => println!(
            "  NOTE: the entry file records {e}, which is NOT what the enclave holds. \
             Publishing the LIVE key. The entry still seeds `local_signer`, so re-run \
             `node-bootstrap` on a fresh entry before `node-config-apply` will accept it."
        ),
        None => println!("  NOTE: the entry file has no ecdh_pubkey; publishing the live key."),
    }

    // The account must exist before it can carry a Domain.
    if fetch_account_info(xrpl_url, &local.xrpl_address)
        .await
        .is_err()
    {
        match faucet_url {
            Some(f) => {
                println!("  account not on chain yet — funding via faucet...");
                faucet_fund(f, &local.xrpl_address).await?;
            }
            None => anyhow::bail!(
                "account {} does not exist on chain and no --faucet-url was given. An \
                 AccountSet cannot be submitted for an account that holds no reserve.",
                local.xrpl_address
            ),
        }
    }

    let signing_pubkey = hex::decode(local.compressed_pubkey.trim_start_matches("0x"))
        .context("entry compressed_pubkey is not valid hex")?;
    let tx_hash = submit_domain_account_set(
        xrpl_url,
        enclave_url,
        &local.address,
        &local.session_key,
        &local.xrpl_address,
        &signing_pubkey,
        &live_ecdh,
    )
    .await
    .context("AccountSet(Domain) submission")?;
    println!("  submitted: {tx_hash}");

    // Confirm the RESULT, not the request. A submitted tx can be dropped, and
    // reporting success off the submission is the defect this whole sweep is about.
    //
    // Poll rather than read once: `account_info` at `ledger_index: validated` cannot
    // see the transaction until the ledger it landed in is validated, ~4s away. A
    // single immediate read reports "not published" on a submission that succeeded —
    // which is a false alarm on a correct operation, and the kind that teaches an
    // operator to ignore the check.
    let mut published: Option<[u8; 33]> = None;
    let mut last_err = String::new();
    for _ in 0..VERIFY_ATTEMPTS {
        match fetch_domain_ecdh_pubkey(xrpl_url, &local.xrpl_address).await {
            Ok(p) => {
                published = Some(p);
                break;
            }
            Err(e) => {
                last_err = format!("{e:#}");
                tokio::time::sleep(std::time::Duration::from_secs(VERIFY_INTERVAL_SECS)).await;
            }
        }
    }
    let published = published.with_context(|| {
        format!(
            "submitted as {tx_hash}, but the record was not readable after {}s — do NOT assume \
             it landed; last error: {last_err}",
            VERIFY_ATTEMPTS * VERIFY_INTERVAL_SECS
        )
    })?;
    ensure_chain_matches_live(&live_ecdh, &hex::encode(published), &local.xrpl_address)?;
    println!();
    println!("✓ on-chain record now matches this enclave's live ECDH identity");
    Ok(())
}

/// Accept either a bare entry file or a full `signers_config.json`, taking
/// `local_signer` from the latter.
///
/// On a live node the entry files are leftovers from earlier rounds — on this
/// cluster node-1 carries two, and NEITHER matches the address currently on the
/// SignerList. The file that actually says who this node is today is
/// `signers_config.json`. Requiring the other one would mean hand-building an
/// artefact to satisfy the tool, which is the shape of an architectural bug, not
/// an operator inconvenience.
fn load_local_signer(json: &str) -> Result<SignerEntry> {
    let v: serde_json::Value = serde_json::from_str(json).context("file is not valid JSON")?;
    if let Some(local) = v.get("local_signer") {
        if local.is_null() {
            // Distinct from the parse failure below on purpose: absent and
            // malformed have different remedies, and "invalid SignerEntry" would
            // send an operator hunting a corrupt field that is not there.
            anyhow::bail!(
                "signers_config carries `local_signer: null` — this node has no identity \
                 recorded in it, so there is nothing to publish. Regenerate the config."
            );
        }
        return serde_json::from_value(local.clone())
            .context("`local_signer` is not a valid SignerEntry");
    }
    serde_json::from_value(v).context("not a SignerEntry and has no `local_signer`")
}

/// The on-chain record must match the key the enclave actually holds. Split out
/// from the three-way check because `publish-domain` needs exactly this half to
/// confirm what it just submitted actually landed.
fn ensure_chain_matches_live(live_hex: &str, chain_hex: &str, xrpl_address: &str) -> Result<()> {
    let norm = |s: &str| {
        s.trim()
            .strip_prefix("0x")
            .unwrap_or_else(|| s.trim().strip_prefix("0X").unwrap_or(s.trim()))
            .to_ascii_lowercase()
    };
    let (live, chain) = (norm(live_hex), norm(chain_hex));
    if live != chain {
        anyhow::bail!(
            "on-chain ECDH record for {xrpl_address} is STALE: AccountSet.Domain publishes \
             {chain}, this node's enclave holds {live}. Every other operator's \
             `node-config-apply` discovers the published value, so writing a roster now \
             spreads the retired key across the cluster and Path-A transport to this node \
             breaks. Re-publish with `publish-domain` first (a rotation does not \
             re-publish). Refusing to write the roster."
        );
    }
    Ok(())
}

/// The three places this node's ECDH identity is recorded must agree: the LIVE
/// enclave (the only authority), the on-chain `AccountSet.Domain` every other
/// operator discovers it from, and the local entry file that seeds `local_signer`.
///
/// Refuses rather than repairs. Re-publishing is an on-chain submission and
/// rewriting the entry file is a bootstrap artefact; doing either silently inside
/// a roster build would hide the rotation that caused the drift.
fn ensure_ecdh_identity_agrees(
    live_hex: &str,
    chain_hex: &str,
    entry_hex: &str,
    xrpl_address: &str,
) -> Result<()> {
    let norm = |s: &str| {
        s.trim()
            .strip_prefix("0x")
            .unwrap_or_else(|| s.trim().strip_prefix("0X").unwrap_or(s.trim()))
            .to_ascii_lowercase()
    };
    let (live, _chain, entry) = (norm(live_hex), norm(chain_hex), norm(entry_hex));
    ensure_chain_matches_live(live_hex, chain_hex, xrpl_address)?;
    if live != entry {
        anyhow::bail!(
            "local node entry for {xrpl_address} is STALE: it records {entry}, this node's \
             enclave holds {live}. The entry seeds `local_signer` in signers_config, so the \
             roster would carry a retired key for this node. Re-run `node-bootstrap` to \
             regenerate the entry. Refusing to write the roster."
        );
    }
    Ok(())
}

fn parse_domain_from_account_info(resp: &serde_json::Value) -> Result<[u8; 33]> {
    let result = &resp["result"];
    if let Some(err) = result["error"].as_str() {
        anyhow::bail!("account_info error: {err}");
    }
    let domain_hex = result["account_data"]["Domain"].as_str().context(
        "account_info missing account_data.Domain — operator has not run `node-bootstrap \
             --publish-domain` yet",
    )?;
    let domain_bytes = hex::decode(domain_hex).context("Domain field is not valid hex")?;
    decode_domain_v1(&domain_bytes)
}

/// Pure-logic argument validation for `escrow_init`. Extracted so the
/// failure modes (too-few/too-many signers, bad quorum, malformed
/// XRPL address) are unit-testable without touching the network. Real
/// network errors during the ceremony are reported separately.
fn validate_escrow_init_args(signers: &[(String, String)], quorum: u32) -> Result<()> {
    if signers.len() < 2 || signers.len() > 32 {
        anyhow::bail!(
            "need 2..=32 signers, got {} (XRPL SignerList limit)",
            signers.len()
        );
    }
    if quorum < 1 || quorum as usize > signers.len() {
        anyhow::bail!("quorum must be in 1..={}, got {}", signers.len(), quorum);
    }
    for (name, addr) in signers {
        decode_xrpl_address(addr)
            .with_context(|| format!("signer {name} has invalid XRPL address {addr:?}"))?;
    }
    Ok(())
}

/// Generate a fresh XRPL secp256k1 family seed: 16 random bytes wrapped
/// in `[0x21] || entropy || sha256_double(prefix||entropy)[..4]`,
/// base58-encoded with the XRPL alphabet. Operator never types this
/// seed; it's persisted to the canonical seed file by `escrow_init` and
/// re-loaded by future runs of `escrow-setup` if the founder ever needs
/// to re-submit (which they cannot post-master-disable).
fn generate_secp256k1_family_seed() -> String {
    use rand::RngCore;
    use sha2::Digest;

    let mut entropy = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut entropy);

    let mut payload = Vec::with_capacity(21);
    payload.push(0x21);
    payload.extend_from_slice(&entropy);

    let h1 = sha2::Sha256::digest(&payload);
    let h2 = sha2::Sha256::digest(h1);
    payload.extend_from_slice(&h2[..4]);

    bs58::encode(&payload)
        .with_alphabet(xrpl_alphabet())
        .into_string()
}

async fn submit_tx_blob(xrpl_url: &str, blob: &[u8]) -> Result<serde_json::Value> {
    let http = reqwest::Client::new();
    let hex = hex::encode_upper(blob);
    info!(blob_len = blob.len(), "submitting tx_blob");
    let resp: serde_json::Value = http
        .post(xrpl_url)
        .json(&serde_json::json!({
            "method": "submit",
            "params": [{"tx_blob": hex}]
        }))
        .send()
        .await
        .context("XRPL submit request failed")?
        .json()
        .await
        .context("XRPL submit response parse failed")?;
    Ok(resp)
}

enum XrplSigningKey {
    Secp256k1(k256::ecdsa::SigningKey),
    Ed25519(ed25519_dalek::SigningKey),
}

struct XrplKeypair {
    key: XrplSigningKey,
    compressed_pubkey_hex: String,
    address: String,
}

impl XrplKeypair {
    fn pubkey_bytes(&self) -> Vec<u8> {
        hex::decode(&self.compressed_pubkey_hex).expect("valid hex")
    }

    fn sign_hash(&self, hash: &[u8; 32]) -> Result<Vec<u8>> {
        match &self.key {
            XrplSigningKey::Secp256k1(sk) => {
                use k256::ecdsa::{signature::hazmat::PrehashSigner, Signature};
                let (sig, _): (Signature, _) = sk
                    .sign_prehash(hash)
                    .map_err(|e| anyhow::anyhow!("secp256k1 signing failed: {e}"))?;
                Ok(sig.to_der().as_bytes().to_vec())
            }
            XrplSigningKey::Ed25519(sk) => {
                use ed25519_dalek::Signer;
                let sig = sk.sign(hash);
                Ok(sig.to_bytes().to_vec())
            }
        }
    }
}

fn derive_address_from_pubkey(pubkey_bytes: &[u8]) -> String {
    use sha2::Digest;
    let sha256 = sha2::Sha256::digest(pubkey_bytes);
    let account_id = ripemd::Ripemd160::digest(sha256);

    let mut payload = Vec::with_capacity(25);
    payload.push(0x00);
    payload.extend_from_slice(&account_id);
    let h1 = sha2::Sha256::digest(&payload);
    let h2 = sha2::Sha256::digest(h1);
    payload.extend_from_slice(&h2[..4]);

    bs58::encode(&payload)
        .with_alphabet(xrpl_alphabet())
        .into_string()
}

fn derive_keypair_from_seed(seed: &str) -> Result<XrplKeypair> {
    use sha2::Digest;

    let decoded = bs58::decode(seed)
        .with_alphabet(xrpl_alphabet())
        .into_vec()
        .context("invalid seed encoding")?;

    if decoded.len() < 21 {
        anyhow::bail!("seed too short: {} bytes", decoded.len());
    }

    // Ed25519 seeds have 3-byte prefix [0x01, 0xE1, 0x4B], entropy at [3..19]
    // secp256k1 seeds have 1-byte prefix [0x21], entropy at [1..17]
    let is_ed25519 =
        decoded.len() >= 23 && decoded[0] == 0x01 && decoded[1] == 0xE1 && decoded[2] == 0x4B;

    if is_ed25519 {
        let entropy = &decoded[3..19];
        // Ed25519: private key = SHA-512(entropy)[0..32]
        let hash = sha2::Sha512::digest(entropy);
        let secret_bytes: [u8; 32] = hash[..32].try_into().unwrap();
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&secret_bytes);
        let verifying_key = signing_key.verifying_key();

        // XRPL Ed25519 pubkey: 0xED prefix + 32 bytes
        let mut pubkey = Vec::with_capacity(33);
        pubkey.push(0xED);
        pubkey.extend_from_slice(verifying_key.as_bytes());
        let pubkey_hex = hex::encode(&pubkey);
        let address = derive_address_from_pubkey(&pubkey);

        return Ok(XrplKeypair {
            key: XrplSigningKey::Ed25519(signing_key),
            compressed_pubkey_hex: pubkey_hex,
            address,
        });
    }

    // secp256k1 derivation per XRPL Family Generator spec
    // (https://xrpl.org/cryptographic-keys.html#key-derivation).
    //
    // The user-visible classic_address is derived from the MASTER
    // keypair, not the ROOT keypair. The previous implementation
    // returned the ROOT keypair, which produces a different address
    // — this silently breaks auth for any user whose wallet was
    // generated by a standard XRPL tool (xrpl-py, XUMM, rippled, ...).
    // See APP-AUTH-2 in SECURITY-REAUDIT-4-FIXPLAN.md Appendix A.
    //
    //   1. ROOT priv  = first valid SHA-512(entropy ‖ counter₁_be32)[:32]
    //   2. INTER priv = first valid SHA-512(root_pub_compressed ‖
    //                                       0u32_be ‖ counter₂_be32)[:32]
    //   3. MASTER priv = (root_priv + inter_priv) mod n
    //   4. classic_address = derive_address(master_pub)
    let entropy = &decoded[1..17];
    use k256::ecdsa::SigningKey;
    use k256::elliptic_curve::PrimeField;
    use k256::Scalar;

    fn derive_priv_from_seed_bytes(seed_bytes: &[u8]) -> anyhow::Result<SigningKey> {
        let mut counter: u32 = 0;
        loop {
            let mut hasher = sha2::Sha512::new();
            hasher.update(seed_bytes);
            hasher.update(counter.to_be_bytes());
            let hash = hasher.finalize();
            if let Ok(sk) = SigningKey::from_slice(&hash[..32]) {
                return Ok(sk);
            }
            counter = counter
                .checked_add(1)
                .context("secp256k1 derivation counter overflow")?;
        }
    }

    // 1. Root priv from seed entropy.
    let root_priv = derive_priv_from_seed_bytes(entropy)
        .context("failed to derive secp256k1 root private key")?;
    let root_pub = root_priv.verifying_key().to_encoded_point(true);
    let root_pub_bytes = root_pub.as_bytes();

    // 2. Intermediate priv from (root_pub ‖ 0u32_be).
    //    The "0u32" is the master sequence id — XRPL only uses 0 here.
    let mut inter_seed = Vec::with_capacity(root_pub_bytes.len() + 4);
    inter_seed.extend_from_slice(root_pub_bytes);
    inter_seed.extend_from_slice(&0u32.to_be_bytes());
    let inter_priv = derive_priv_from_seed_bytes(&inter_seed)
        .context("failed to derive secp256k1 intermediate private key")?;

    // 3. Master priv = (root + intermediate) mod n.
    let root_scalar = Scalar::from_repr(root_priv.to_bytes())
        .into_option()
        .context("root_priv → scalar")?;
    let inter_scalar = Scalar::from_repr(inter_priv.to_bytes())
        .into_option()
        .context("inter_priv → scalar")?;
    let master_scalar = root_scalar + inter_scalar;
    let signing_key = SigningKey::from_slice(&master_scalar.to_repr())
        .context("master scalar → SigningKey (would zero out only with negligible probability)")?;

    // 4. Master pubkey + classic address.
    let verifying_key = signing_key.verifying_key();
    let compressed = verifying_key.to_encoded_point(true);
    let compressed_bytes = compressed.as_bytes();
    let pubkey_hex = hex::encode(compressed_bytes);
    let address = derive_address_from_pubkey(compressed_bytes);

    Ok(XrplKeypair {
        key: XrplSigningKey::Secp256k1(signing_key),
        compressed_pubkey_hex: pubkey_hex,
        address,
    })
}

#[allow(dead_code)] // utility helper kept for CLI debugging scripts
fn derive_xrpl_address_from_seed(seed: &str) -> Result<String> {
    Ok(derive_keypair_from_seed(seed)?.address)
}

// ── config-init ───────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct FullSignersConfig {
    escrow_address: String,
    #[serde(default)]
    escrow_seed: String,
    quorum: u32,
    #[serde(default)]
    signer_list_set_tx_hash: String,
    signers: Vec<SignerEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_signer: Option<SignerEntry>,
}

pub async fn config_init(
    entry_files: &[std::path::PathBuf],
    escrow_address: &str,
    quorum: u32,
    output: &std::path::Path,
) -> Result<()> {
    println!("Config Init");
    println!("===========");

    let mut signers = Vec::new();
    for path in entry_files {
        let data = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let entry: SignerEntry = serde_json::from_str(&data)
            .with_context(|| format!("invalid JSON in {}", path.display()))?;
        println!("  + {} → {}", entry.name, entry.xrpl_address);
        signers.push(entry);
    }

    if signers.is_empty() {
        anyhow::bail!("no signer entries provided");
    }

    if quorum as usize > signers.len() {
        anyhow::bail!(
            "quorum ({}) cannot exceed signer count ({})",
            quorum,
            signers.len()
        );
    }

    let config = FullSignersConfig {
        escrow_address: escrow_address.to_string(),
        escrow_seed: String::new(),
        quorum,
        signer_list_set_tx_hash: String::new(),
        signers,
        local_signer: None,
    };

    let json = serde_json::to_string_pretty(&config)?;
    std::fs::write(output, &json)
        .with_context(|| format!("failed to write {}", output.display()))?;

    println!(
        "\nCreated {} with {} signers, quorum={}",
        output.display(),
        config.signers.len(),
        quorum
    );
    println!("\nNext steps:");
    println!("  1. Add escrow_seed to the config (keep it secret!)");
    println!(
        "  2. Run `escrow-setup --signers-config {} --escrow-seed <seed>`",
        output.display()
    );

    Ok(())
}

// ── operator-add ──────────────────────────────────────────────

pub async fn operator_add(
    enclave_url: &str,
    name: &str,
    config_path: &std::path::Path,
    xrpl_url: Option<&str>,
    escrow_seed: Option<&str>,
) -> Result<()> {
    println!("Operator Add");
    println!("============");
    println!("Enclave: {enclave_url}");
    println!("Name:    {name}");
    println!("Config:  {}", config_path.display());
    println!();

    let config_data = std::fs::read_to_string(config_path)
        .with_context(|| format!("cannot read {}", config_path.display()))?;
    let mut config: FullSignersConfig =
        serde_json::from_str(&config_data).context("invalid signers config JSON")?;

    if config.signers.iter().any(|s| s.name == name) {
        anyhow::bail!("signer '{name}' already exists in config");
    }

    // Step 1: Generate keypair
    // O-L4: operator_add targets the local enclave — enforce loopback
    // and reuse the shared factory.
    crate::http_helpers::ensure_loopback_url(enclave_url)
        .context("operator_add requires a loopback enclave URL (O-L4)")?;
    let http = crate::http_helpers::loopback_http_client(std::time::Duration::from_secs(30))?;

    println!("[1/3] Generating keypair in enclave...");
    let resp: GenerateResponse = http
        .post(format!("{enclave_url}/pool/generate"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .context("failed to reach enclave")?
        .json()
        .await?;

    if resp.status != "success" {
        anyhow::bail!("enclave failed: {}", resp.message.unwrap_or_default());
    }

    let eth_address = resp.address.context("missing address")?;
    let uncompressed_pubkey = resp.public_key.context("missing public_key")?;
    let session_key = resp.session_key.context("missing session_key")?;

    // Step 2: Derive XRPL address
    println!("[2/3] Deriving XRPL address...");
    let xrpl_address = xrpl_signer::pubkey_to_xrpl_address(&uncompressed_pubkey)?;
    let compressed_hex = {
        let raw = hex::decode(
            uncompressed_pubkey
                .strip_prefix("0x")
                .unwrap_or(&uncompressed_pubkey),
        )?;
        hex::encode_upper(&xrpl_signer::compress_pubkey(&raw)?)
    };

    println!("  XRPL address:     {xrpl_address}");
    println!("  Compressed pubkey: {compressed_hex}");

    let entry = SignerEntry {
        name: name.to_string(),
        enclave_url: enclave_url.to_string(),
        address: eth_address,
        session_key,
        compressed_pubkey: compressed_hex,
        xrpl_address: xrpl_address.clone(),
        ecdh_pubkey: None,
    };

    // Step 3: Update config
    println!("[3/3] Updating config...");
    config.signers.push(entry);

    let json = serde_json::to_string_pretty(&config)?;
    std::fs::write(config_path, &json)
        .with_context(|| format!("failed to write {}", config_path.display()))?;

    println!("  Added signer #{} ({})", config.signers.len(), name);
    println!("  Config saved to {}", config_path.display());

    // Optional: re-submit SignerListSet if credentials provided
    if let (Some(xrpl_url), Some(seed)) = (xrpl_url, escrow_seed) {
        println!(
            "\n  Re-submitting SignerListSet with {} signers...",
            config.signers.len()
        );
        let escrow_addr = if config.escrow_address.is_empty() {
            None
        } else {
            Some(config.escrow_address.as_str())
        };
        escrow_setup(xrpl_url, config_path, seed, escrow_addr, false).await?;
    } else {
        println!("\nNext: run `escrow-setup` to update the on-chain SignerListSet");
    }

    Ok(())
}

// ── sign-request (Bug 4) ───────────────────────────────────────

/// The path portion of a URL, as the server's `request.uri().path()` would report it.
///
/// Deliberately tolerant: a bare path is returned unchanged, so `--url /admin/x` works as well
/// as a full URL, and a `unix:` form is handled by the caller before this is reached.
fn uri_path_of(url: &str) -> String {
    let after_scheme = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => return url.split('?').next().unwrap_or(url).to_string(),
    };
    match after_scheme.find('/') {
        Some(i) => after_scheme[i..]
            .split('?')
            .next()
            .unwrap_or(&after_scheme[i..])
            .to_string(),
        None => "/".to_string(),
    }
}

fn sign_body(
    keypair: &XrplKeypair,
    method: &str,
    uri_path: &str,
    body: &[u8],
    timestamp: u64,
) -> Result<String> {
    use sha2::Digest;

    let mut hasher = sha2::Sha256::new();
    // THE DOMAIN IS DERIVED FROM THE PATH, not from a flag. `crate::auth::is_admin_path` is the
    // same predicate the verifier applies to the same input, so the two cannot disagree — and
    // an operator has nothing to remember. A flag you can forget produces a signature the
    // server rejects, which is fail-closed but reads as a confusing 401.
    if crate::auth::is_admin_path(uri_path) {
        hasher.update(b"xperp/v1/admin|");
        hasher.update(method.as_bytes());
        hasher.update(b"|");
        hasher.update(uri_path.as_bytes());
        hasher.update(b"|");
        hasher.update(body);
        hasher.update(b"|");
    } else {
        hasher.update(body);
    }
    hasher.update(timestamp.to_string().as_bytes());
    let hash: [u8; 32] = hasher.finalize().into();

    let sig_bytes = keypair.sign_hash(&hash)?;
    Ok(hex::encode(&sig_bytes))
}

pub async fn sign_request(seed: &str, method: &str, url: &str, body: Option<&str>) -> Result<()> {
    let keypair = derive_keypair_from_seed(seed)?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let body_bytes = body.unwrap_or("").as_bytes();
    // The PATH, not the whole URL: the verifier sees `request.uri().path()`, so the signer must
    // hash the same substring. Taking it from the URL rather than asking the operator for it
    // keeps one source of truth.
    let uri_path = uri_path_of(url);
    let sig_hex = sign_body(&keypair, method, &uri_path, body_bytes, timestamp)?;

    println!("# XRPL address: {}", keypair.address);
    println!("# Public key:   {}", keypair.compressed_pubkey_hex);
    println!();

    let mut cmd = format!(
        "curl -X {method} '{url}' \\\n  -H 'Content-Type: application/json' \\\n  -H 'X-XRPL-Address: {}' \\\n  -H 'X-XRPL-PublicKey: {}' \\\n  -H 'X-XRPL-Signature: {sig_hex}' \\\n  -H 'X-XRPL-Timestamp: {timestamp}'",
        keypair.address, keypair.compressed_pubkey_hex,
    );
    if let Some(b) = body {
        cmd.push_str(&format!(" \\\n  -d '{b}'"));
    }

    println!("{cmd}");
    Ok(())
}

// ── withdraw (Bug 4) ───────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn cli_withdraw(
    api_url: &str,
    seed: &str,
    amount: &str,
    destination: &str,
    destination_tag: Option<u32>,
    escrow: &str,
    xrpl_url: &str,
    valid_ledgers: u32,
    nonce_override: Option<u64>,
) -> Result<()> {
    let keypair = derive_keypair_from_seed(seed)?;

    // The account's own authorisation (docs/withdrawal-authorization-v1.md): every enclave that
    // signs the Payment verifies it. nonce = the cluster's last_withdraw_nonce + 1; max_ledger =
    // the current validated ledger + a short window.
    let nonce = match nonce_override {
        Some(n) => n,
        None => {
            let (status, bal) = fetch_balance_json(api_url, &keypair).await?;
            let last = bal["data"]["last_withdraw_nonce"]
                .as_str()
                .map(|s| s.to_string())
                .or_else(|| bal["data"]["last_withdraw_nonce"].as_u64().map(|v| v.to_string()))
                .with_context(|| format!(
                    "the cluster did not report last_withdraw_nonce (HTTP {status}) — pass --nonce explicitly"
                ))?;
            last.parse::<u64>()
                .context("last_withdraw_nonce is not a u64")?
                .checked_add(1)
                .context("nonce overflow")?
        }
    };
    let validated = crate::unl_policy::own_validated_ledger(xrpl_url)
        .await
        .context("reading the validated ledger for max_ledger")?;
    let max_ledger = u32::try_from(validated)
        .ok()
        .and_then(|v| v.checked_add(valid_ledgers))
        .context("max_ledger overflows u32")?;
    let drops = crate::withdraw_auth::xrp_to_drops(amount)?;
    let escrow_id = crate::xrpl_signer::decode_xrpl_address(escrow).context("invalid --escrow")?;
    let user_id = crate::xrpl_signer::decode_xrpl_address(&keypair.address)?;
    let dest_id =
        crate::xrpl_signer::decode_xrpl_address(destination).context("invalid --destination")?;
    let msg = crate::withdraw_auth::message(
        &escrow_id,
        &user_id,
        drops,
        &dest_id,
        destination_tag,
        nonce,
        max_ledger,
    );
    let auth_sig = keypair.sign_hash(&crate::withdraw_auth::digest(&msg))?;

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let mut body = serde_json::json!({
        "user_id": keypair.address,
        "amount": amount,
        "destination": destination,
        "user_pubkey": keypair.compressed_pubkey_hex,
        "user_sig": hex::encode(&auth_sig),
        "auth_nonce": nonce.to_string(),
        "max_ledger": max_ledger,
    });
    if let Some(tag) = destination_tag {
        body["destination_tag"] = serde_json::json!(tag);
    }
    let body_str = serde_json::to_string(&body)?;
    // A product route, never an admin one, so this takes the public canonical — which
    // `sign_body` selects from the path rather than from a parameter here.
    let sig_hex = sign_body(
        &keypair,
        "POST",
        "/v1/perp/withdraw",
        body_str.as_bytes(),
        timestamp,
    )?;

    println!("Withdraw");
    println!("========");
    println!("From:        {}", keypair.address);
    println!("Amount:      {amount}");
    println!("Destination: {destination}");
    if let Some(tag) = destination_tag {
        println!("Dest Tag:    {tag}");
    }
    println!("Nonce:       {nonce}");
    println!("Valid until: ledger {max_ledger}");
    println!("API:         {api_url}");
    println!();

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;

    let resp = http
        .post(format!("{api_url}/v1/withdraw"))
        .header("Content-Type", "application/json")
        .header("X-XRPL-Address", &keypair.address)
        .header("X-XRPL-PublicKey", &keypair.compressed_pubkey_hex)
        .header("X-XRPL-Signature", &sig_hex)
        .header("X-XRPL-Timestamp", timestamp.to_string())
        .body(body_str)
        .send()
        .await
        .context("failed to reach API")?;

    let status = resp.status();
    let resp_body: serde_json::Value = resp.json().await.context("invalid JSON response")?;
    let pretty = serde_json::to_string_pretty(&resp_body)?;

    if status.is_success() {
        println!("✓ {pretty}");
    } else {
        println!("✗ HTTP {status}\n{pretty}");
    }

    Ok(())
}

// ── deposit binding (PERP_BIND_AUTH_v1) ──────────────────────────

/// The `/v1/deposit-binding` body for one probe deposit, signed by `seed`'s key over the
/// PERP_BIND_AUTH_v1 statement (crate::bind_auth). Offline: nothing is sent. `sender` defaults to
/// the key's own address (v1 binds self-deposits only).
pub fn deposit_binding_body(
    seed: &str,
    escrow: &str,
    sender: Option<&str>,
    dest_tag: u32,
    probe_tx_hash: &str,
    expiry: u64,
) -> Result<serde_json::Value> {
    let keypair = derive_keypair_from_seed(seed)?;
    let escrow_id = crate::xrpl_signer::decode_xrpl_address(escrow).context("invalid --escrow")?;
    let sender = sender.unwrap_or(&keypair.address);
    let sender_id = crate::xrpl_signer::decode_xrpl_address(sender).context("invalid --sender")?;
    let binder_id = crate::xrpl_signer::decode_xrpl_address(&keypair.address)?;
    let probe: [u8; 32] = hex::decode(probe_tx_hash)
        .ok()
        .and_then(|v| v.try_into().ok())
        .context("--probe-tx-hash must be 64 hex chars")?;
    let msg =
        crate::bind_auth::message(&escrow_id, &sender_id, dest_tag, &probe, &binder_id, expiry);
    let sig = keypair.sign_hash(&crate::bind_auth::digest(&msg))?;
    Ok(serde_json::json!({
        "sender_addr": sender,
        "dest_tag": dest_tag,
        "probe_tx_hash": hex::encode(probe),
        "expiry": expiry,
        "pubkey": keypair.compressed_pubkey_hex,
        "sig": hex::encode(sig),
    }))
}

/// The enclave refuses a binding whose expiry is more than `BAUTH_MAX_TTL` (3600 s) past its trusted
/// time, and its trusted time (the XRPL close time) trails wall time. The default window must land
/// inside (now, now + 3600] when the batch applies: long enough to outlast the round trip, short
/// enough to stay under the bound even with the clock lag. An explicit `--expiry` is the caller's.
pub const BIND_MIN_VALID_SECS: u64 = 60;
pub const BIND_MAX_VALID_SECS: u64 = 3000;

pub fn check_bind_valid_secs(expiry: Option<u64>, valid_secs: u64) -> Result<()> {
    if expiry.is_none() && !(BIND_MIN_VALID_SECS..=BIND_MAX_VALID_SECS).contains(&valid_secs) {
        anyhow::bail!(
            "--valid-secs must be {BIND_MIN_VALID_SECS}..={BIND_MAX_VALID_SECS}: the enclave refuses an \
             expiry more than 3600 s past its ledger clock"
        );
    }
    Ok(())
}

/// Print the signed `/v1/deposit-binding` body. `valid_secs` from now (ripple epoch) unless an
/// explicit `expiry` is given.
pub fn cli_sign_deposit_binding(
    seed: &str,
    escrow: &str,
    sender: Option<&str>,
    dest_tag: u32,
    probe_tx_hash: &str,
    expiry: Option<u64>,
    valid_secs: u64,
) -> Result<()> {
    check_bind_valid_secs(expiry, valid_secs)?;
    let expiry = match expiry {
        Some(e) => e,
        None => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            .checked_sub(crate::price_publisher::RIPPLE_EPOCH_OFFSET_SECS)
            .and_then(|t| t.checked_add(valid_secs))
            .context("clock before the ripple epoch, or expiry overflow")?,
    };
    let body = deposit_binding_body(seed, escrow, sender, dest_tag, probe_tx_hash, expiry)?;
    println!("{}", serde_json::to_string_pretty(&body)?);
    Ok(())
}

// ── balance (Bug 4) ────────────────────────────────────────────

pub async fn cli_balance(api_url: &str, seed: &str) -> Result<()> {
    let keypair = derive_keypair_from_seed(seed)?;
    let (status, body) = fetch_balance_json(api_url, &keypair).await?;
    let pretty = serde_json::to_string_pretty(&body)?;
    if status.is_success() {
        println!("{pretty}");
    } else {
        println!("✗ HTTP {status}\n{pretty}");
    }
    Ok(())
}

async fn fetch_balance_json(
    api_url: &str,
    keypair: &XrplKeypair,
) -> Result<(reqwest::StatusCode, serde_json::Value)> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let uri_path = format!("/v1/account/balance?user_id={}", keypair.address);
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(uri_path.as_bytes());
    hasher.update(timestamp.to_string().as_bytes());
    let hash: [u8; 32] = hasher.finalize().into();

    let sig_bytes = keypair.sign_hash(&hash)?;
    let sig_hex = hex::encode(&sig_bytes);

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;

    let resp = http
        .get(format!("{api_url}{uri_path}"))
        .header("X-XRPL-Address", &keypair.address)
        .header("X-XRPL-PublicKey", &keypair.compressed_pubkey_hex)
        .header("X-XRPL-Signature", &sig_hex)
        .header("X-XRPL-Timestamp", timestamp.to_string())
        .send()
        .await
        .context("failed to reach API")?;

    let status = resp.status();
    let body: serde_json::Value = resp.json().await.context("invalid JSON response")?;
    Ok((status, body))
}

/// Fetches a previously-submitted XRPL transaction by hash via the
/// `tx` JSON-RPC method with `binary: true`. Returns the signed
/// binary blob (as upper-hex) and the ledger index it was validated
/// in. Bails if the tx is not validated or the response shape is
/// unexpected.
async fn fetch_signerlist_set_tx(xrpl_url: &str, tx_hash: &str) -> Result<(String, u64)> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let body = serde_json::json!({
        "method": "tx",
        "params": [{
            "transaction": tx_hash,
            "binary": true,
        }],
    });
    let resp: serde_json::Value = http
        .post(xrpl_url)
        .json(&body)
        .send()
        .await
        .context("tx request failed")?
        .json()
        .await
        .context("invalid JSON from tx")?;
    parse_signerlist_set_tx_response(&resp)
        .with_context(|| format!("failed to extract tx {tx_hash}"))
}

fn parse_signerlist_set_tx_response(resp: &serde_json::Value) -> Result<(String, u64)> {
    let result = &resp["result"];
    if let Some(err) = result["error"].as_str() {
        anyhow::bail!("tx error: {err}");
    }
    if result["validated"].as_bool() != Some(true) {
        anyhow::bail!("tx not validated");
    }
    let blob = result["tx"]
        .as_str()
        .context("tx response missing result.tx (binary blob)")?
        .to_string();
    let ledger_index = result["ledger_index"]
        .as_u64()
        .context("tx response missing result.ledger_index")?;
    Ok((blob, ledger_index))
}

/// Refuse to seal unless the operator NAMED the escrow and the seed
/// file agrees.
///
/// The failure this exists for is not hypothetical. On 2026-10-08 the
/// canonical seed path `~/.secrets/perp-dex-xrpl/escrow-testnet.json`
/// held the seed of a RETIRED escrow on Hetzner, sgx-node-2 and
/// sgx-node-3 — three machines of four, including the one ceremonies
/// are driven from. Only sgx-node-1 had the live escrow. A rotation on
/// 07-30 wrote the new seed on node-1 and made a `.bak` of the old one
/// on the other two, then never replaced their actual file.
///
/// Nothing noticed, because nothing compared. `seal-initial` is the
/// sharpest consumer of this file: it seals an escrow and its signer
/// roster as the enclave's version=1 authority. Fed the stale file it
/// would have sealed a dead account, succeeded, and left the cluster
/// with a sealed authority over an escrow nobody uses.
///
/// So the gate is not "is the file self-consistent" — the retired file
/// is perfectly self-consistent, which is exactly why it was silent.
/// The gate is that a human states which account this is for, and the
/// file has to match. The address is public; the live one comes off any
/// node's unauthenticated `/v1/system/status` as `deposit_address`.
fn check_expected_escrow(seed_escrow: &str, expect: &str, seed_file: &Path) -> Result<()> {
    let expect = expect.trim();
    if expect.is_empty() {
        anyhow::bail!(
            "--expect-escrow is empty. Name the escrow this ceremony is for; \
             read the live one off any node with \
             `curl -s http://localhost:3000/v1/system/status | jq -r .deposit_address`"
        );
    }
    if seed_escrow != expect {
        anyhow::bail!(
            "REFUSING to seal: {} names escrow {}, but --expect-escrow says {}.\n\
             A seed file that disagrees with the escrow you meant is the shape that \
             put a RETIRED escrow at this canonical path on three of four machines \
             (2026-10-08). Check which account the cluster actually runs:\n\
             \x20 curl -s http://localhost:3000/v1/system/status | jq -r .deposit_address",
            seed_file.display(),
            seed_escrow,
            expect
        );
    }
    Ok(())
}

/// Phase 2.2-B — `signerlist-seal-initial` subcommand. Each operator
/// runs this once on their own node after the founder publishes the
/// escrow + SignerListSet tx hash. Reads the escrow seed file for
/// the on-chain anchor (escrow address, SignerListSet tx hash,
/// quorum, signer roster), fetches the signed binary blob and
/// ledger index from XRPL via `tx` with `binary: true`, decodes
/// every r-address to a 20-byte AccountID, and POSTs the resulting
/// payload to `<enclave_url>/admin/signerlist/seal-initial` so the
/// enclave can seal the SignerList as its version=1 baseline. After
/// success the enclave persists the sealed entry and subsequent
/// `signerlist seal-update` calls (Phase 2.2-C) accept proposed
/// version=2.
pub async fn signerlist_seal_initial(
    xrpl_url: &str,
    seed_file: &Path,
    enclave_url: &str,
    expect_escrow: &str,
) -> Result<()> {
    let content = std::fs::read_to_string(seed_file)
        .with_context(|| format!("cannot read {}", seed_file.display()))?;
    let seed: serde_json::Value = serde_json::from_str(&content)
        .with_context(|| format!("invalid JSON in {}", seed_file.display()))?;

    let escrow_address = seed["escrow_address"]
        .as_str()
        .context("seed file missing escrow_address")?;
    check_expected_escrow(escrow_address, expect_escrow, seed_file)?;
    let tx_hash = seed["signer_list_set_tx_hash"]
        .as_str()
        .context("seed file missing signer_list_set_tx_hash")?;
    let quorum = seed["quorum"]
        .as_u64()
        .context("seed file missing quorum")? as u32;
    let signers = seed["signers"]
        .as_array()
        .context("seed file missing signers array")?;

    let escrow_id = decode_xrpl_address(escrow_address)?;
    let escrow_id_hex = hex::encode(escrow_id);

    // XRPL canonicalizes SignerEntries by AccountID ascending byte
    // order when emitting the SignerListSet blob. The enclave's
    // seal-initial step 6(f) compares supplied signers byte-for-byte
    // against the blob's parsed entries, so the payload here MUST be
    // in the same canonical order — seed file's "signers" array
    // (sorted by operator name) won't match.
    let mut decoded_signers: Vec<[u8; 20]> = signers
        .iter()
        .map(|s| {
            let addr = s["xrpl_address"]
                .as_str()
                .context("signer entry missing xrpl_address")?;
            decode_xrpl_address(addr)
        })
        .collect::<Result<Vec<_>>>()?;
    decoded_signers.sort();
    let signers_payload: Vec<serde_json::Value> = decoded_signers
        .iter()
        .map(|id| {
            serde_json::json!({
                "account_id": hex::encode(id),
                "weight": 1u32,
            })
        })
        .collect();

    println!("Fetching SignerListSet tx {tx_hash} from XRPL...");
    let (blob_hex, ledger_index) = fetch_signerlist_set_tx(xrpl_url, tx_hash).await?;
    println!("  ledger_index: {ledger_index}");
    println!("  blob_len: {} hex chars", blob_hex.len());

    crate::http_helpers::ensure_loopback_url(enclave_url)
        .context("signerlist-seal-initial enclave_url must be loopback")?;
    let http = crate::http_helpers::loopback_http_client(std::time::Duration::from_secs(30))?;
    let url = format!(
        "{}/admin/signerlist/seal-initial",
        enclave_url.trim_end_matches('/')
    );
    let payload = serde_json::json!({
        "escrow_account_id": escrow_id_hex,
        "quorum_threshold": quorum,
        "ledger_index": ledger_index,
        "tx_hash": tx_hash.to_lowercase(),
        "signed_xrpl_tx_blob": blob_hex.to_lowercase(),
        "signers": signers_payload,
    });

    info!(escrow = %escrow_address, %tx_hash, ledger_index, "posting seal-initial");
    let resp = http
        .post(&url)
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("POST {url} failed"))?;
    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .context("invalid JSON from seal-initial")?;
    if !status.is_success() {
        anyhow::bail!("seal-initial returned HTTP {status}: {body}");
    }
    if body["status"].as_str() != Some("ok") {
        anyhow::bail!("seal-initial rejected: {body}");
    }
    println!("seal-initial OK: {body}");
    Ok(())
}

/// Phase 2.2-D — `signerlist-bootstrap-rotate` subcommand. Operator
/// runs once on any participating node after `escrow-init` has
/// landed the master-signed initial SignerListSet (and disabled
/// master). Calls the local orchestrator daemon's
/// `/admin/signerlist-bootstrap-rotate` admin route, which:
///   1. Reads current SignerList from XRPL (master-installed).
///   2. Rebuilds the identical SignerListSet tx.
///   3. Collects signatures from all current operators via the
///      libp2p signing relay.
///   4. Submits the multisig-cosigned envelope to XRPL.
///   5. POSTs the validated blob to local enclave's
///      `/admin/signerlist/seal-initial` so the enclave seals
///      version=1.
///
/// On success this CLI optionally rewrites the escrow seed file's
/// `signer_list_set_tx_hash` so peer operators running
/// `signerlist-seal-initial` use the multisig-cosigned tx instead
/// of the master-signed one.
pub async fn signerlist_bootstrap_rotate(
    admin_url: &str,
    dry_run: bool,
    seed_file_to_update: Option<&Path>,
) -> Result<()> {
    let url = format!(
        "{}/admin/signerlist-bootstrap-rotate",
        admin_url.trim_end_matches('/')
    );
    let body = serde_json::json!({"dry_run": dry_run});

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()?;
    info!(%url, dry_run, "posting signerlist-bootstrap-rotate");
    let resp = http
        .post(&url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {url} failed"))?;
    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .context("invalid JSON from signerlist-bootstrap-rotate")?;
    if !status.is_success() {
        anyhow::bail!("signerlist-bootstrap-rotate HTTP {status}: {body}");
    }
    println!(
        "bootstrap-rotate response: {}",
        serde_json::to_string_pretty(&body)?
    );

    if dry_run {
        return Ok(());
    }

    let new_hash = body["xrpl_tx_hash"]
        .as_str()
        .context("response missing xrpl_tx_hash")?;

    if let Some(seed_path) = seed_file_to_update {
        let content = std::fs::read_to_string(seed_path)
            .with_context(|| format!("cannot read {}", seed_path.display()))?;
        let mut seed: serde_json::Value = serde_json::from_str(&content)
            .with_context(|| format!("invalid JSON in {}", seed_path.display()))?;
        let old_hash = seed["signer_list_set_tx_hash"]
            .as_str()
            .unwrap_or("")
            .to_string();
        seed["signer_list_set_tx_hash"] = serde_json::Value::String(new_hash.to_string());
        let new_content = serde_json::to_string_pretty(&seed)?;
        std::fs::write(seed_path, new_content)
            .with_context(|| format!("cannot write {}", seed_path.display()))?;
        println!(
            "updated {}: signer_list_set_tx_hash {} → {}",
            seed_path.display(),
            old_hash,
            new_hash
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_binding_validity_window_stays_inside_the_enclave_bound() {
        assert!(
            super::check_bind_valid_secs(None, 300).is_ok(),
            "the default (300 s) is accepted"
        );
        assert!(super::check_bind_valid_secs(None, super::BIND_MAX_VALID_SECS).is_ok());
        assert!(
            super::check_bind_valid_secs(None, super::BIND_MAX_VALID_SECS + 1).is_err(),
            "too close to 3600"
        );
        assert!(
            super::check_bind_valid_secs(None, super::BIND_MIN_VALID_SECS - 1).is_err(),
            "too short"
        );
        assert!(
            super::check_bind_valid_secs(Some(1), 0).is_ok(),
            "an explicit expiry is the caller's"
        );
        const _: () = assert!(
            super::BIND_MAX_VALID_SECS + 120 < 3600,
            "headroom for the ledger clock lag"
        );
    }

    /// Scope C end to end, Rust half: the published XRPL secp256k1 vector seed derives the
    /// published address, and signs the withdrawal-authorisation message for that account. The
    /// pubkey + DER signature printed here are pinned in the enclave's test_withdraw_auth.cpp,
    /// which verifies them with libsecp256k1 and derives the same address — so the client's
    /// signing and the enclave's verification are tested against EACH OTHER, not just a digest.
    #[test]
    fn withdraw_auth_signed_by_a_known_seed() {
        let kp = derive_keypair_from_seed("snoPBrXtMeMyMHUVTgbuqAfg1SUTb").unwrap();
        assert_eq!(
            kp.address, "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "XRPL published vector"
        );
        let user = crate::xrpl_signer::decode_xrpl_address(&kp.address).unwrap();
        let msg = crate::withdraw_auth::message(
            &[0x11; 20],
            &user,
            5_000_000,
            &[0x22; 20],
            None,
            1,
            1000,
        );
        let d = crate::withdraw_auth::digest(&msg);
        let sig = kp.sign_hash(&d).unwrap();
        // RFC 6979: deterministic, so the exact bytes are pinned on both sides.
        assert_eq!(
            kp.compressed_pubkey_hex,
            "0330e7fc9d56bb25d6893ba3f317ae5bcf33b3291bd63db32654a313222f7fd020"
        );
        assert_eq!(
            hex::encode(d),
            "a4c2fdc31fc03bfe1b7a28976d7e5b4eae1809765c3b865d89226e83d3967689"
        );
        assert_eq!(
            hex::encode(&sig),
            "304402205d53d458b0c38102e8d66ad1e43d7c0b4ce306b6deac566d62ed4cc4000a06b102205fec66580286af1ca7a4be16e27bc5d09a14701da8253426035a693a15d608de"
        );
    }

    /// PERP_BIND_AUTH_v1 end to end from the published XRPL vector seed: the CLI's body parses
    /// (crate::bind_auth) and its signature verifies over the statement the enclave rebuilds.
    #[test]
    fn deposit_binding_signed_by_a_known_seed() {
        use k256::ecdsa::signature::hazmat::PrehashVerifier;
        let escrow = crate::membership_projection::account_id_to_r_address(&[0x11; 20]);
        let probe = "a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf";
        let b = deposit_binding_body(
            "snoPBrXtMeMyMHUVTgbuqAfg1SUTb",
            &escrow,
            None,
            7,
            probe,
            800_000_030,
        )
        .unwrap();
        assert_eq!(b["sender_addr"], "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh");
        // RFC 6979: deterministic, so the exact bytes are pinned on both sides (the enclave's
        // test_perp_deposit.cpp verifies this signature).
        assert_eq!(
            b["sig"],
            "3045022100fa76635afe090c9e9b39aefd911d1809689326312f6b30f20d636cba9215c26902203c2d0a290a1b43ef79016850356d9975559ed24bd0652efcdaedf4b546a29c1b"
        );
        let r = crate::bind_auth::parse_request(b.to_string().as_bytes()).unwrap();
        assert_eq!(r.user_id, "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh");
        let binder = crate::xrpl_signer::decode_xrpl_address(&r.user_id).unwrap();
        let m = crate::bind_auth::message(
            &[0x11; 20],
            &binder,
            7,
            &r.probe_tx_hash,
            &binder,
            800_000_030,
        );
        let vk = k256::ecdsa::VerifyingKey::from_sec1_bytes(&r.pubkey).unwrap();
        let sig = k256::ecdsa::Signature::from_der(&r.sig).unwrap();
        assert!(vk
            .verify_prehash(&crate::bind_auth::digest(&m), &sig)
            .is_ok());
        let other = crate::bind_auth::message(
            &[0x12; 20],
            &binder,
            7,
            &r.probe_tx_hash,
            &binder,
            800_000_030,
        );
        assert!(
            vk.verify_prehash(&crate::bind_auth::digest(&other), &sig)
                .is_err(),
            "not for another escrow"
        );
    }

    use super::*;

    /// The messages must name the flags of the CALLER, not a hardcoded spelling.
    ///
    /// They were hardcoded to "--escrow-seed", and the moment `sign-request` reused this
    /// function its refusal told the operator to use options that command does not have —
    /// which is how a shared helper lies on behalf of a caller it has never heard of.
    #[test]
    fn the_refusal_names_the_callers_own_flags() {
        let e = resolve_seed(None, None, "seed").unwrap_err().to_string();
        assert!(e.contains("--seed") && e.contains("--seed-file"), "{e}");
        assert!(
            !e.contains("escrow"),
            "named a flag the caller does not have: {e}"
        );

        let e2 = resolve_seed(None, None, "escrow-seed")
            .unwrap_err()
            .to_string();
        assert!(e2.contains("--escrow-seed-file"), "{e2}");
    }

    // The real 2026-10-08 case, as a test: both files are internally
    // perfect, and that is the point. The retired escrow's seed names
    // its own account, its own signers, its own tx hash — a validator
    // that only checked self-consistency would pass it. What makes it
    // wrong is external: it is not the escrow the cluster runs.
    #[test]
    fn seal_refuses_a_self_consistent_seed_for_the_wrong_escrow() {
        let retired = "rUY1bpf7X2ySfY1AL2PFKCSXyQKNpMWQGD";
        let live = "rfYnJDSAeFuDCUTq2oYbckbJcz3gAJTNCd";
        let err = check_expected_escrow(retired, live, Path::new("/s/escrow-testnet.json"))
            .expect_err(
                "a seed naming the retired escrow must not seal when the live one was named",
            );
        let msg = format!("{err}");
        // The refusal has to name BOTH accounts. "escrow mismatch" would
        // leave the operator to go and look up which file was stale.
        assert!(
            msg.contains(retired),
            "refusal must name what the file says: {msg}"
        );
        assert!(
            msg.contains(live),
            "refusal must name what was expected: {msg}"
        );
        assert!(
            msg.contains("/s/escrow-testnet.json"),
            "refusal must name the file it read: {msg}"
        );
    }

    #[test]
    fn seal_admits_the_escrow_the_operator_named() {
        let live = "rfYnJDSAeFuDCUTq2oYbckbJcz3gAJTNCd";
        check_expected_escrow(live, live, Path::new("/s/escrow-testnet.json"))
            .expect("the matching case must pass, or the gate is just a wall");
        // Trimmed, because the value usually arrives through a shell
        // substitution and `jq -r` output carries a newline.
        check_expected_escrow(
            live,
            "  rfYnJDSAeFuDCUTq2oYbckbJcz3gAJTNCd\n",
            Path::new("/s/x"),
        )
        .expect("surrounding whitespace is a shell artefact, not a mismatch");
    }

    #[test]
    fn seal_refuses_an_empty_expectation_rather_than_treating_it_as_a_wildcard() {
        let err = check_expected_escrow(
            "rfYnJDSAeFuDCUTq2oYbckbJcz3gAJTNCd",
            "   ",
            Path::new("/s/x"),
        )
        .expect_err("an empty --expect-escrow must not pass for anything");
        assert!(
            format!("{err}").contains("--expect-escrow"),
            "the refusal must name the flag the operator has to pass"
        );
    }

    #[test]
    fn resolve_seed_prefers_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed");
        std::fs::write(&path, "shSeedValueOnFirstLine\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let got = resolve_seed(None, Some(&path), "escrow-seed").unwrap();
        assert_eq!(got, "shSeedValueOnFirstLine");
    }

    #[test]
    fn resolve_escrow_seed_accepts_argv_with_warning() {
        let got = resolve_seed(Some("shArgvSeed"), None, "escrow-seed").unwrap();
        assert_eq!(got, "shArgvSeed");
    }

    #[test]
    fn resolve_escrow_seed_rejects_both() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed");
        std::fs::write(&path, "sh\n").unwrap();
        assert!(resolve_seed(Some("s"), Some(&path), "escrow-seed").is_err());
    }

    #[test]
    fn resolve_escrow_seed_rejects_neither() {
        assert!(resolve_seed(None, None, "escrow-seed").is_err());
    }

    #[test]
    fn resolve_escrow_seed_rejects_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed");
        std::fs::write(&path, "\n").unwrap();
        assert!(resolve_seed(None, Some(&path), "escrow-seed").is_err());
    }

    // ── Phase 2.1c-A Domain-field encoding (multi-operator §3.3) ─

    #[test]
    fn encode_domain_v1_format_lowercases_and_prefixes() {
        let pk_upper = "03D3869DF7C134DA8066006A6304C3F3AFB9357BABE6326F5D8655A3DD2DE0CF57";
        let got = encode_domain_v1(pk_upper);
        assert_eq!(
            got,
            "xperp-ecdh-v1:03d3869df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57"
        );
        // 14 prefix chars + 66 hex chars = 80 bytes — well within
        // XRPL's 256-byte Domain limit.
        assert_eq!(got.len(), 80);
    }

    #[test]
    fn encode_domain_v1_idempotent_on_lowercase() {
        let pk_lower = "03d3869df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57";
        assert_eq!(encode_domain_v1(pk_lower).len(), 80);
    }

    #[test]
    fn local_signer_is_read_from_either_file_shape() {
        let entry = r#"{"name":"n1","enclave_url":"u","address":"0xabc","session_key":"sk",
            "compressed_pubkey":"02aa","xrpl_address":"rEntry"}"#;
        assert_eq!(
            super::load_local_signer(entry).unwrap().xrpl_address,
            "rEntry"
        );
        // The shape a live node actually has.
        let cfg = r#"{"escrow_address":"rEsc","escrow_seed":"","quorum":2,
            "signer_list_set_tx_hash":"","signers":[],
            "local_signer":{"name":"n1","enclave_url":"u","address":"0xabc",
            "session_key":"sk","compressed_pubkey":"02aa","xrpl_address":"rLocal"}}"#;
        assert_eq!(
            super::load_local_signer(cfg).unwrap().xrpl_address,
            "rLocal"
        );
    }

    #[test]
    fn a_config_without_a_local_signer_is_refused_not_silently_empty() {
        // A node absent from its own config must not publish for a default
        // identity; it must say so.
        let cfg = r#"{"escrow_address":"rEsc","escrow_seed":"","quorum":2,
            "signer_list_set_tx_hash":"","signers":[],"local_signer":null}"#;
        let err = super::load_local_signer(cfg).unwrap_err().to_string();
        // Pin the REASON, not the word: the fallback parse error also mentions
        // `local_signer`, so asserting that alone passes with the guard deleted.
        assert!(err.contains("no identity"), "got: {err}");
        assert!(!err.contains("not a valid SignerEntry"), "got: {err}");
    }

    #[test]
    fn ecdh_identity_all_three_agree_case_and_prefix_insensitive() {
        // The three sources are written by different code paths: the enclave returns
        // 0x-prefixed lowercase, node-bootstrap stores uppercase, the chain carries
        // lowercase hex. Agreement must survive that, or the check fires on formatting
        // and operators learn to ignore it.
        assert!(super::ensure_ecdh_identity_agrees(
            "0x03D3869DF7C134DA8066006A6304C3F3AFB9357BABE6326F5D8655A3DD2DE0CF57",
            "03d3869df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "03D3869DF7C134DA8066006A6304C3F3AFB9357BABE6326F5D8655A3DD2DE0CF57",
            "rTest",
        )
        .is_ok());
    }

    #[test]
    fn ecdh_identity_refuses_when_the_chain_record_is_stale() {
        // The rotation case: enclave moved on, Domain still advertises the old key.
        let err = super::ensure_ecdh_identity_agrees(
            "03aa69df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "03d3869df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "03aa69df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "rNode1",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("on-chain"), "got: {err}");
        assert!(err.contains("rNode1"), "got: {err}");
        // The remedy named must be the one that WORKS on an existing account:
        // `node-bootstrap --publish-domain` generates a fresh key first.
        assert!(err.contains("publish-domain"), "got: {err}");
        assert!(
            !err.contains("node-bootstrap --publish-domain"),
            "got: {err}"
        );
    }

    #[test]
    fn ecdh_identity_refuses_when_the_entry_file_is_stale() {
        // Distinct failure: the chain is current but the file that seeds local_signer
        // is not, so the roster would carry a retired key for THIS node.
        let err = super::ensure_ecdh_identity_agrees(
            "03aa69df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "03aa69df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "03d3869df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "rNode2",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("local node entry"), "got: {err}");
        assert!(err.contains("node-bootstrap"), "got: {err}");
        // Must NOT blame the chain: the operator would go re-publish a correct record.
        assert!(!err.contains("on-chain ECDH record"), "got: {err}");
    }

    #[test]
    fn ecdh_identity_refuses_a_missing_entry_value_rather_than_passing_it() {
        // An absent entry value arrives here as "" (unwrap_or_default). Empty must not
        // read as agreement.
        assert!(super::ensure_ecdh_identity_agrees(
            "03aa69df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "03aa69df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57",
            "",
            "rNode3",
        )
        .is_err());
    }

    #[test]
    fn decode_domain_v1_round_trips_with_encode() {
        let pk_hex = "03D3869DF7C134DA8066006A6304C3F3AFB9357BABE6326F5D8655A3DD2DE0CF57";
        let encoded = encode_domain_v1(pk_hex);
        let decoded = decode_domain_v1(encoded.as_bytes()).unwrap();
        assert_eq!(hex::encode(decoded).to_uppercase(), pk_hex);
    }

    #[test]
    fn decode_domain_v1_rejects_missing_prefix() {
        let raw = "03d3869df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0cf57";
        let err = decode_domain_v1(raw.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("xperp-ecdh-v1"), "got: {err}");
    }

    #[test]
    fn decode_domain_v1_rejects_wrong_length_pubkey() {
        // 32 bytes of hex (64 chars), not 33 — well-formed hex but
        // wrong length → length-check failure, not codec failure.
        let bad = "xperp-ecdh-v1:03d3869df7c134da8066006a6304c3f3afb9357babe6326f5d8655a3dd2de0c1";
        // Make sure we built an even-length hex (33 - 1 = 32 bytes = 64 chars).
        assert_eq!(
            bad.strip_prefix("xperp-ecdh-v1:").unwrap().len(),
            64,
            "fixture must be even-length hex"
        );
        let err = decode_domain_v1(bad.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("wrong length"), "got: {err}");
    }

    #[test]
    fn decode_domain_v1_rejects_non_utf8() {
        let bad: [u8; 4] = [0xff, 0xfe, 0xfd, 0xfc];
        let err = decode_domain_v1(&bad).unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "got: {err}");
    }

    // ── Phase 2.1c-B escrow-init helpers ───────────────────────────

    fn three_valid_signers() -> Vec<(String, String)> {
        vec![
            ("node-1".into(), "rKe1hu3iRvyRnJB4xHBMXvzEwsnXTHMxnJ".into()),
            ("node-2".into(), "rL3LYCP6gkduRoiD9pB6KDEUyNVPXeDo2j".into()),
            ("node-3".into(), "rwoAC7KZD3UYtzpWSB4jQUt1qvQjhqXTUn".into()),
        ]
    }

    #[test]
    fn validate_escrow_init_accepts_2_of_3() {
        validate_escrow_init_args(&three_valid_signers(), 2).unwrap();
    }

    #[test]
    fn validate_escrow_init_rejects_one_signer() {
        let one = three_valid_signers()
            .into_iter()
            .take(1)
            .collect::<Vec<_>>();
        let err = validate_escrow_init_args(&one, 1).unwrap_err();
        assert!(err.to_string().contains("need 2..=32"), "got: {err}");
    }

    #[test]
    fn validate_escrow_init_rejects_quorum_zero() {
        let err = validate_escrow_init_args(&three_valid_signers(), 0).unwrap_err();
        assert!(err.to_string().contains("quorum must be"), "got: {err}");
    }

    #[test]
    fn validate_escrow_init_rejects_quorum_above_n() {
        let err = validate_escrow_init_args(&three_valid_signers(), 4).unwrap_err();
        assert!(err.to_string().contains("quorum must be"), "got: {err}");
    }

    #[test]
    fn validate_escrow_init_rejects_invalid_signer_address() {
        let mut bad = three_valid_signers();
        bad[1].1 = "rThisIsNotAValidAddress".into();
        let err = validate_escrow_init_args(&bad, 2).unwrap_err();
        // The bs58 decoder calls a malformed XRPL address an "invalid
        // encoding"; surface that distinct from quorum errors.
        assert!(
            err.to_string().contains("invalid XRPL address") || err.to_string().contains("invalid"),
            "got: {err}"
        );
    }

    #[test]
    fn family_seed_starts_with_s_and_decodes_back() {
        let seed = generate_secp256k1_family_seed();
        // XRPL secp256k1 family seeds always start with 's' and are
        // typically 29 chars long (1-byte prefix + 16 entropy +
        // 4 checksum, base58-encoded).
        assert!(seed.starts_with('s'), "got: {seed}");
        assert!(
            seed.len() == 29 || seed.len() == 28,
            "unexpected length {} for seed {seed}",
            seed.len()
        );
        // Decoding via the same path as `derive_keypair_from_seed`
        // round-trips: produces the right entropy length.
        let decoded = bs58::decode(&seed)
            .with_alphabet(xrpl_alphabet())
            .into_vec()
            .expect("seed must decode");
        assert_eq!(
            decoded.len(),
            21,
            "expected 1+16+4 bytes, got {}",
            decoded.len()
        );
        assert_eq!(
            decoded[0], 0x21,
            "expected secp256k1 family-seed prefix 0x21"
        );
    }

    #[test]
    fn family_seed_derives_to_a_valid_xrpl_keypair() {
        // The derived keypair must have a valid r-address (round-trip
        // through `decode_xrpl_address`) — proves the seed is usable
        // immediately by the rest of the XRPL flow.
        let seed = generate_secp256k1_family_seed();
        let kp = derive_keypair_from_seed(&seed).expect("freshly-generated seed must derive");
        decode_xrpl_address(&kp.address).expect("derived address must be valid XRPL r-address");
    }

    // ── Phase 2.1c-C node-config-apply parsers ─────────────────────

    #[test]
    fn parse_signer_list_response_extracts_quorum_and_addresses() {
        let resp = serde_json::json!({
            "result": {
                "account_objects": [
                    {
                        "LedgerEntryType": "SignerList",
                        "SignerQuorum": 2,
                        "SignerEntries": [
                            {"SignerEntry": {"Account": "rKe1hu3iRvyRnJB4xHBMXvzEwsnXTHMxnJ", "SignerWeight": 1}},
                            {"SignerEntry": {"Account": "rL3LYCP6gkduRoiD9pB6KDEUyNVPXeDo2j", "SignerWeight": 1}},
                            {"SignerEntry": {"Account": "rwoAC7KZD3UYtzpWSB4jQUt1qvQjhqXTUn", "SignerWeight": 1}},
                        ],
                    }
                ]
            }
        });
        let (addrs, quorum) = parse_signer_list_response(&resp).unwrap();
        assert_eq!(quorum, 2);
        assert_eq!(addrs.len(), 3);
        assert_eq!(addrs[0], "rKe1hu3iRvyRnJB4xHBMXvzEwsnXTHMxnJ");
    }

    #[test]
    fn parse_signer_list_response_rejects_account_without_signerlist() {
        let resp = serde_json::json!({"result": {"account_objects": []}});
        let err = parse_signer_list_response(&resp).unwrap_err();
        assert!(
            err.to_string().contains("no SignerList") || err.to_string().contains("escrow"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_signer_list_response_propagates_xrpl_error() {
        let resp = serde_json::json!({"result": {"error": "actNotFound"}});
        let err = parse_signer_list_response(&resp).unwrap_err();
        assert!(err.to_string().contains("actNotFound"), "got: {err}");
    }

    // ── Phase 2.2-B signerlist-seal-initial parsers ────────────────

    #[test]
    fn parse_signerlist_set_tx_response_extracts_blob_and_ledger() {
        let resp = serde_json::json!({
            "result": {
                "validated": true,
                "tx": "1200082200000000240000000168400000000000000C",
                "ledger_index": 12345678u64,
                "hash": "ED7BCFEA7079BF1988E130D55560F64C7732CEF604232A40B0F31962B1BE733E",
            }
        });
        let (blob, ledger) = parse_signerlist_set_tx_response(&resp).unwrap();
        assert_eq!(blob, "1200082200000000240000000168400000000000000C");
        assert_eq!(ledger, 12345678);
    }

    #[test]
    fn parse_signerlist_set_tx_response_rejects_unvalidated() {
        let resp = serde_json::json!({
            "result": {
                "validated": false,
                "tx": "12000822",
                "ledger_index": 1u64,
            }
        });
        let err = parse_signerlist_set_tx_response(&resp).unwrap_err();
        assert!(err.to_string().contains("not validated"), "got: {err}");
    }

    #[test]
    fn parse_signerlist_set_tx_response_propagates_xrpl_error() {
        let resp = serde_json::json!({"result": {"error": "txnNotFound"}});
        let err = parse_signerlist_set_tx_response(&resp).unwrap_err();
        assert!(err.to_string().contains("txnNotFound"), "got: {err}");
    }

    #[test]
    fn parse_signerlist_set_tx_response_rejects_missing_blob() {
        let resp = serde_json::json!({
            "result": {"validated": true, "ledger_index": 1u64}
        });
        let err = parse_signerlist_set_tx_response(&resp).unwrap_err();
        assert!(err.to_string().contains("result.tx"), "got: {err}");
    }

    #[test]
    fn parse_signerlist_set_tx_response_rejects_missing_ledger_index() {
        let resp = serde_json::json!({
            "result": {"validated": true, "tx": "12"}
        });
        let err = parse_signerlist_set_tx_response(&resp).unwrap_err();
        assert!(err.to_string().contains("ledger_index"), "got: {err}");
    }

    #[test]
    fn parse_domain_from_account_info_round_trips_with_encode_v1() {
        // Round-trip a real-looking ECDH pubkey through the on-chain
        // representation: encode_domain_v1 → ASCII bytes → hex (which is
        // how XRPL stores Domain) → parse → 33-byte pubkey.
        let pk_hex_upper = "03D3869DF7C134DA8066006A6304C3F3AFB9357BABE6326F5D8655A3DD2DE0CF57";
        let domain_str = encode_domain_v1(pk_hex_upper);
        let domain_hex = hex::encode_upper(domain_str.as_bytes());
        let resp = serde_json::json!({
            "result": {"account_data": {"Domain": domain_hex}}
        });
        let pk = parse_domain_from_account_info(&resp).unwrap();
        assert_eq!(hex::encode(pk).to_uppercase(), pk_hex_upper);
    }

    #[test]
    fn parse_domain_from_account_info_rejects_missing_domain() {
        let resp = serde_json::json!({"result": {"account_data": {}}});
        let err = parse_domain_from_account_info(&resp).unwrap_err();
        assert!(err.to_string().contains("Domain"), "got: {err}");
    }

    #[test]
    fn parse_domain_from_account_info_rejects_wrong_prefix() {
        // Domain is hex-encoded ASCII for "example.com" — common but
        // not our protocol prefix. Should fail.
        let domain_hex = hex::encode_upper(b"example.com");
        let resp = serde_json::json!({
            "result": {"account_data": {"Domain": domain_hex}}
        });
        let err = parse_domain_from_account_info(&resp).unwrap_err();
        assert!(
            err.to_string().contains("xperp-ecdh-v1") || err.to_string().contains("prefix"),
            "got: {err}"
        );
    }

    #[test]
    fn family_seed_two_calls_produce_different_seeds() {
        // Cheap entropy sanity check: two consecutive calls must NOT
        // produce the same seed. Probability of collision is 2^-128
        // when entropy is sound.
        let a = generate_secp256k1_family_seed();
        let b = generate_secp256k1_family_seed();
        assert_ne!(a, b, "two consecutive calls produced the same seed");
    }

    // ── XRPL key derivation conformance (APP-AUTH-2) ───────────
    //
    // Test vectors come from the XRPL spec
    // https://xrpl.org/cryptographic-keys.html#key-derivation
    // The secp256k1 path requires the family-generator (root +
    // intermediate → master); a root-only derivation produces a
    // different address and silently breaks auth for any user
    // whose wallet was generated by a standard XRPL tool.

    #[test]
    fn derive_keypair_secp256k1_xrpl_spec_vector() {
        // XRPL spec test vector — secp256k1.
        let seed = "snoPBrXtMeMyMHUVTgbuqAfg1SUTb";
        let expected_address = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let expected_pubkey = "0330E7FC9D56BB25D6893BA3F317AE5BCF33B3291BD63DB32654A313222F7FD020";

        let kp = derive_keypair_from_seed(seed)
            .expect("derive_keypair_from_seed must accept the canonical XRPL secp256k1 seed");
        assert_eq!(
            kp.address, expected_address,
            "secp256k1 master address mismatch — XRPL family generator (root + intermediate → master) is not implemented"
        );
        assert_eq!(
            kp.compressed_pubkey_hex.to_uppercase(),
            expected_pubkey,
            "secp256k1 master pubkey mismatch"
        );
    }

    #[test]
    fn derive_keypair_ed25519_xrpl_spec_vector() {
        // XRPL ed25519 — verified against xrpl-py 2026-04-26 for the same
        // seed. Our ed25519 path is correct (no family generator on
        // ed25519); this test pins the canonical mapping so it stays
        // correct. The seed/address pair may also be cross-checked on
        // https://xrpl.org/accounts/{address} via testnet faucet.
        let seed = "sEdTM1uX8pu2do5XvTnutH6HsouMaM2";
        let expected_address = "rG31cLyErnqeVj2eomEjBZtq7PYaupGYzL";
        let expected_pubkey = "EDA57EBBCB502C2009EFE17229E8DC865DCCB192C52D7888D624DC9EBADDB815F0";

        let kp = derive_keypair_from_seed(seed).expect("ed25519 seed must derive");
        assert_eq!(kp.address, expected_address, "ed25519 address mismatch");
        assert_eq!(
            kp.compressed_pubkey_hex.to_uppercase(),
            expected_pubkey,
            "ed25519 pubkey mismatch"
        );
    }
}
