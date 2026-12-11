//! The SIM harness governance authority — three PUBLIC test role keys at threshold 2 — driven through the
//! operator CLI the way operators run it: each role signs with its own key file (`--role-key`, `--sig-out`,
//! through `scripts/gov-roles.sh sign`), and `gov-combine-sigs` assembles the bundle. Every governance
//! signing subcommand is covered: the membership descriptor (founding and a transition), the MRENCLAVE
//! allowlist, the node UNL policy and the log genesis.
//!
//! Full-capture break-test at the combine step: an adversary holding k - 1 = 1 role cannot assemble a bundle
//! (one role, the same role twice, one role + a foreign key, one role + a signature over another
//! descriptor); a key that is not a role cannot even sign; 2 distinct roles combine, in role order,
//! into exactly the bytes the enclave SIM harness submits (`gov_sigs` in log-harness.py: the same
//! deterministic ed25519 over the same public seeds).
//!
//! The role keys are the ones the enclave SIM build bakes (`Enclave/gov_authority_sim_test.h`). Their
//! private halves are SHA-256 of public strings: throwaway TEST keys, never trusted by a production build.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_perp-dex-orchestrator");

/// The SIM test roles, role 1 first — byte-identical to `gov_authority_sim_test.h` and `GOV_ROLE_PUBS`.
const SIM_ROLE_PUBS: [&str; 3] = [
    "07c243cb861ec5a736182cfa811390feb5a93e77d387f793c50a98e587c07554",
    "9f76eb05d1390d94fae4d580e5376be34db4d42935b25c8469921466f3df9ba5",
    "7d5ca002c2301c72286be8e5ff4cf5277f7662d48e60a252fa5eb6486736c6b7",
];
const SIM_THRESHOLD: usize = 2;

const ESCROW: &str = "rfYnJDSAeFuDCUTq2oYbckbJcz3gAJTNCd";
const SIGNERS: [&str; 3] = [
    "rLhfThErMKRGH6zxRZtZNtCmTdR6VMz5tQ",
    "r4XFTXGYM81tgNWw6su3jG7E7PLpVm7YBa",
    "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
];

fn sha(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

fn role_seed(i: usize) -> [u8; 32] {
    sha(&format!(
        "PERP SIM HARNESS GOVERNANCE ROLE {i} - PUBLIC, NOT A REAL KEY"
    ))
}

fn foreign_seed() -> [u8; 32] {
    sha("PERP SIM HARNESS - NOT A GOVERNANCE ROLE - PUBLIC, NOT A REAL KEY")
}

fn pub_of(seed: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(seed).verifying_key().to_bytes()
}

/// `--expect-gov-pub` x3 + `--expect-gov-threshold 2`: the SIM authority instead of the baked one.
fn sim_authority_args() -> Vec<String> {
    let mut a = Vec::new();
    for p in SIM_ROLE_PUBS {
        a.push("--expect-gov-pub".to_string());
        a.push(p.to_string());
    }
    a.push("--expect-gov-threshold".to_string());
    a.push(SIM_THRESHOLD.to_string());
    a
}

fn ssh_str(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    out.extend_from_slice(b);
}

/// An unencrypted openssh-key-v1 private key for `seed` (the format the CLI and ssh-keygen read).
fn openssh_private(seed: &[u8; 32], comment: &str) -> String {
    use base64::Engine;
    let pk = pub_of(seed);
    let mut pubblob = Vec::new();
    ssh_str(&mut pubblob, b"ssh-ed25519");
    ssh_str(&mut pubblob, &pk);
    let mut sec = Vec::new();
    sec.extend_from_slice(&[7, 7, 7, 7, 7, 7, 7, 7]); // two equal checkints
    ssh_str(&mut sec, b"ssh-ed25519");
    ssh_str(&mut sec, &pk);
    let mut both = seed.to_vec();
    both.extend_from_slice(&pk);
    ssh_str(&mut sec, &both);
    ssh_str(&mut sec, comment.as_bytes());
    let mut pad = 1u8;
    while sec.len() % 8 != 0 {
        sec.push(pad);
        pad += 1;
    }
    let mut blob = b"openssh-key-v1\0".to_vec();
    ssh_str(&mut blob, b"none");
    ssh_str(&mut blob, b"none");
    ssh_str(&mut blob, b"");
    blob.extend_from_slice(&1u32.to_be_bytes());
    ssh_str(&mut blob, &pubblob);
    ssh_str(&mut blob, &sec);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&blob);
    let mut lines = String::new();
    for chunk in b64.as_bytes().chunks(70) {
        lines.push_str(std::str::from_utf8(chunk).unwrap());
        lines.push('\n');
    }
    format!("-----BEGIN OPENSSH PRIVATE KEY-----\n{lines}-----END OPENSSH PRIVATE KEY-----\n")
}

fn openssh_public(seed: &[u8; 32], comment: &str) -> String {
    use base64::Engine;
    let mut blob = Vec::new();
    ssh_str(&mut blob, b"ssh-ed25519");
    ssh_str(&mut blob, &pub_of(seed));
    format!(
        "ssh-ed25519 {} {comment}\n",
        base64::engine::general_purpose::STANDARD.encode(&blob)
    )
}

/// A role directory as `gov-roles.sh init` lays it out: `<dir>/gov-role.key` (0600) + `.pub`.
fn role_dir(base: &Path, name: &str, seed: &[u8; 32]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let d = base.join(name);
    std::fs::create_dir_all(&d).unwrap();
    let k = d.join("gov-role.key");
    std::fs::write(&k, openssh_private(seed, name)).unwrap();
    std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(d.join("gov-role.key.pub"), openssh_public(seed, name)).unwrap();
    d
}

fn gov_roles_sh() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/gov-roles.sh")
}

fn text(o: &Output) -> String {
    format!(
        "rc={:?}\n{}{}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn field(o: &Output, key: &str) -> Option<String> {
    String::from_utf8_lossy(&o.stdout).lines().find_map(|l| {
        l.strip_prefix(key)
            .map(|v| v.trim_start_matches(':').trim().to_string())
    })
}

/// (role pub, digest, sig) of a `perp-gov-role-sig v1` file.
fn read_role_sig(p: &Path) -> ([u8; 32], [u8; 32], [u8; 64]) {
    let t = std::fs::read_to_string(p).unwrap();
    let get = |k: &str| {
        t.lines()
            .find_map(|l| l.strip_prefix(&format!("{k} ")))
            .map(|v| hex::decode(v.trim()).unwrap())
            .unwrap_or_else(|| panic!("{k} missing in {}", p.display()))
    };
    (
        get("role_pub").try_into().unwrap(),
        get("digest").try_into().unwrap(),
        get("sig").try_into().unwrap(),
    )
}

fn write_role_sig(p: &Path, role_pub: &[u8; 32], digest: &[u8; 32], sig: &[u8; 64]) {
    std::fs::write(
        p,
        format!(
            "perp-gov-role-sig v1\nrole_pub {}\ndigest {}\nsig {}\n",
            hex::encode(role_pub),
            hex::encode(digest),
            hex::encode(sig)
        ),
    )
    .unwrap();
}

fn combine(files: &[&Path]) -> Output {
    let mut c = Command::new(BIN);
    c.arg("gov-combine-sigs");
    for f in files {
        c.arg("--sig-file").arg(f);
    }
    c.args(sim_authority_args()).output().unwrap()
}

/// The governance signing subcommands, each with arguments for one descriptor.
fn descriptor_cases() -> Vec<(&'static str, Vec<String>)> {
    let (z, mr, ed) = ("00".repeat(32), "ab".repeat(32), "cd".repeat(32));
    let (prev2, gov_mr) = ("11".repeat(32), "ee".repeat(32));
    let (z, mr, ed, prev2, gov_mr) = (
        z.as_str(),
        mr.as_str(),
        ed.as_str(),
        prev2.as_str(),
        gov_mr.as_str(),
    );
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let mut founding = s(&[
        "sign-descriptor-digest",
        "--op",
        "set",
        "--escrow",
        ESCROW,
        "--proposed-epoch",
        "1",
        "--prev-epoch-hash",
        z,
        "--quorum",
        "2",
    ]);
    let mut transition = s(&[
        "sign-descriptor-digest",
        "--op",
        "add",
        "--escrow",
        ESCROW,
        "--proposed-epoch",
        "2",
        "--prev-epoch-hash",
        prev2,
        "--quorum",
        "2",
        "--new-member-mrenclave",
        mr,
    ]);
    for a in SIGNERS {
        founding.extend(["--signer".to_string(), a.to_string()]);
        transition.extend(["--signer".to_string(), a.to_string()]);
    }
    vec![
        ("membership founding (consent / seal-initial)", founding),
        ("membership transition (consent)", transition),
        (
            "MRENCLAVE allowlist",
            s(&[
                "sign-mrenclave-govern-descriptor",
                "--op",
                "add",
                "--mrenclave",
                mr,
                "--escrow",
                ESCROW,
                "--proposed-epoch",
                "1",
                "--prev-allowlist-hash",
                z,
                "--governing-mrenclave",
                gov_mr,
                "--membership-epoch-digest",
                ed,
            ]),
        ),
        (
            "node UNL policy",
            s(&[
                "sign-unl-policy-descriptor",
                "--escrow",
                ESCROW,
                "--proposed-epoch",
                "1",
                "--prev-unl-hash",
                z,
                "--pinned-ledger-seq",
                "1000",
                "--quorum-num",
                "5",
                "--quorum-den",
                "6",
                "--governing-mrenclave",
                gov_mr,
                "--membership-epoch-digest",
                ed,
            ]),
        ),
        (
            "log genesis",
            s(&[
                "sign-log-genesis-descriptor",
                "--escrow",
                ESCROW,
                "--pinned-ledger-seq",
                "1000",
                "--quorum-num",
                "4",
                "--quorum-den",
                "5",
                "--governing-mrenclave",
                gov_mr,
                "--membership-epoch-digest",
                ed,
            ]),
        ),
    ]
}

#[test]
fn sim_roles_are_the_baked_sim_table() {
    for (i, want) in SIM_ROLE_PUBS.iter().enumerate() {
        assert_eq!(
            hex::encode(pub_of(&role_seed(i + 1))),
            *want,
            "role {}",
            i + 1
        );
    }
    let f = hex::encode(pub_of(&foreign_seed()));
    assert!(!SIM_ROLE_PUBS.contains(&f.as_str()));
}

#[test]
fn every_signing_subcommand_needs_two_distinct_sim_roles() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs: Vec<PathBuf> = (1..=3)
        .map(|i| role_dir(tmp.path(), &format!("gov-role-{i}"), &role_seed(i)))
        .collect();
    let stranger = role_dir(tmp.path(), "not-a-role", &foreign_seed());
    let auth = sim_authority_args();
    let vk: Vec<VerifyingKey> = SIM_ROLE_PUBS
        .iter()
        .map(|h| VerifyingKey::from_bytes(&hex::decode(h).unwrap().try_into().unwrap()).unwrap())
        .collect();

    for (case, args) in descriptor_cases() {
        let sig_dir = tmp
            .path()
            .join(format!("sigs-{}", case.replace([' ', '/', '(', ')'], "_")));
        // Honest path: each role signs through the operator wrapper, with its own key file.
        for (i, d) in dirs.iter().enumerate() {
            let o = Command::new("bash")
                .arg(gov_roles_sh())
                .args(["sign", "--role-dir"])
                .arg(d)
                .arg("--sig-dir")
                .arg(&sig_dir)
                .arg("--")
                .args(&args)
                .args(&auth)
                .env("PERP_ORCH_BIN", BIN)
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "{case}: role {} signs: {}",
                i + 1,
                text(&o)
            );
            let who = field(&o, "signed as role").unwrap_or_default();
            assert!(
                who.starts_with(&format!("{} of 3 (threshold 2)", i + 1)),
                "{case}: role {} reported as {who:?}",
                i + 1
            );
        }
        let f: Vec<PathBuf> = (1..=3)
            .map(|i| sig_dir.join(format!("gov-role-{i}.sig")))
            .collect();
        let parts: Vec<_> = f.iter().map(|p| read_role_sig(p)).collect();
        let digest = parts[0].1;
        for (i, (rp, d, s)) in parts.iter().enumerate() {
            assert_eq!(
                hex::encode(rp),
                SIM_ROLE_PUBS[i],
                "{case}: role {} file",
                i + 1
            );
            assert_eq!(*d, digest, "{case}: one descriptor across roles");
            // Independent of the CLI's own verify: the enclave's check, RFC 8032 over the 32-byte digest.
            vk[i]
                .verify(&digest, &Signature::from_bytes(s))
                .unwrap_or_else(|e| panic!("{case}: role {} sig: {e}", i + 1));
            // The deterministic signature the SIM harness computes from the same public seed.
            let again = SigningKey::from_bytes(&role_seed(i + 1))
                .sign(&digest)
                .to_bytes();
            assert_eq!(
                *s,
                again,
                "{case}: role {} is the harness's signature",
                i + 1
            );
        }

        // 2 distinct roles combine — any pair, in any order — into role order, the harness's bytes.
        for (a, b) in [(0usize, 1usize), (1, 2), (2, 0), (1, 0)] {
            let o = combine(&[&f[a], &f[b]]);
            assert!(
                o.status.success(),
                "{case}: roles {}+{}: {}",
                a + 1,
                b + 1,
                text(&o)
            );
            let (lo, hi) = (a.min(b), a.max(b));
            let want = hex::encode([parts[lo].2, parts[hi].2].concat());
            assert_eq!(
                field(&o, "descriptor_sigs_hex").as_deref(),
                Some(want.as_str()),
                "{case}: roles {}+{} bundle",
                a + 1,
                b + 1
            );
            assert_eq!(field(&o, "descriptor_digest"), Some(hex::encode(digest)));
        }
        // The wrapper's combine over all three role files.
        let o = Command::new("bash")
            .arg(gov_roles_sh())
            .args(["combine", "--sig-dir"])
            .arg(&sig_dir)
            .arg("--")
            .args(&auth)
            .env("PERP_ORCH_BIN", BIN)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{case}: gov-roles.sh combine: {}",
            text(&o)
        );

        // k - 1 = 1 role: whatever the adversary assembles is refused.
        let foreign = tmp.path().join(format!("{}-foreign.sig", case.len()));
        let fsk = SigningKey::from_bytes(&foreign_seed());
        write_role_sig(
            &foreign,
            &pub_of(&foreign_seed()),
            &digest,
            &fsk.sign(&digest).to_bytes(),
        );
        let other = tmp.path().join(format!("{}-other.sig", case.len()));
        let od: [u8; 32] = Sha256::digest(b"another descriptor").into();
        let rsk = SigningKey::from_bytes(&role_seed(2));
        write_role_sig(&other, &vk[1].to_bytes(), &od, &rsk.sign(&od).to_bytes());
        for (label, files, why) in [
            (
                "role 1 alone",
                vec![&f[0]],
                "1 distinct governance role(s) signed; 2 required",
            ),
            (
                "role 3 alone",
                vec![&f[2]],
                "1 distinct governance role(s) signed; 2 required",
            ),
            (
                "the same role twice",
                vec![&f[0], &f[0]],
                "1 distinct governance role(s) signed; 2 required",
            ),
            (
                "role 2 + a foreign key",
                vec![&f[1], &foreign],
                "not a governance role key",
            ),
            (
                "role 3 twice + a foreign key",
                vec![&f[2], &f[2], &foreign],
                "not a governance role key",
            ),
            (
                "role 1 + role 2 over another descriptor",
                vec![&f[0], &other],
                "different descriptor",
            ),
        ] {
            let fs: Vec<&Path> = files.iter().map(|p| p.as_path()).collect();
            let o = combine(&fs);
            assert!(
                !o.status.success(),
                "{case}: {label} must be refused: {}",
                text(&o)
            );
            assert!(
                text(&o).contains(why),
                "{case}: {label}: expected {why:?}: {}",
                text(&o)
            );
        }
        // A key that is not a role cannot sign at all (and writes no role file).
        let sf = tmp.path().join("stranger.sig");
        let o = Command::new(BIN)
            .args(&args)
            .args(&auth)
            .arg("--role-key")
            .arg(stranger.join("gov-role.key"))
            .arg("--sig-out")
            .arg(&sf)
            .output()
            .unwrap();
        assert!(
            !o.status.success(),
            "{case}: a non-role key signs: {}",
            text(&o)
        );
        assert!(
            !sf.exists(),
            "{case}: a non-role key wrote a role signature file"
        );
    }
}
