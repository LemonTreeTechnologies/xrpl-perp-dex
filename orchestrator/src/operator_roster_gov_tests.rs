//! Roster signature BUNDLES under a 2-of-3 governance-role authority, against a REAL ssh-keygen.
//! Mirrors the enclave's descriptor cases: 0/1/2/3 roles, the same role twice, a foreign key, and
//! signatures over a different roster. Throwaway keys only, generated per test in a tempdir.

use super::*;
use crate::gov_authority::GovAuthority;

const ESCROW: &str = "rfYnJDSAeFuDCUTq2oYbckbJcz3gAJTNCd";

fn roster(version: u64) -> Vec<u8> {
    format!(
        r#"
version = {version}
cluster_escrow = "{ESCROW}"

[[operators]]
handle = "alice"
xrpl_address = "rAlice00000000000000000000000000000"
ops = ["mrenclave-govern"]
"#
    )
    .into_bytes()
}

/// Same rule as the sibling SSHSIG tests: skip on a dev box without `ssh-keygen -Y`, never in CI.
fn unavailable() -> bool {
    if probe_ssh_keygen().is_ok() {
        return false;
    }
    if std::env::var_os("CI").is_some() {
        panic!("CI: ssh-keygen -Y unavailable — the role-bundle SSHSIG tests would skip");
    }
    eprintln!("ssh-keygen -Y unavailable (not CI); skipping role-bundle SSHSIG tests");
    true
}

/// One role: its own directory and key, like `scripts/gov-roles.sh init` lays them out.
struct Role {
    key: std::path::PathBuf,
    raw: [u8; 32],
}

fn role(dir: &std::path::Path, name: &str) -> Role {
    let d = dir.join(name);
    std::fs::create_dir_all(&d).unwrap();
    let key = d.join("gov-role.key");
    let ok = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", name, "-f"])
        .arg(&key)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success());
    let line = std::fs::read_to_string(d.join("gov-role.key.pub")).unwrap();
    Role {
        raw: ed25519_raw_from_ssh_pubkey(&line).unwrap(),
        key,
    }
}

/// SSHSIG `payload` with `r`'s key in `namespace`; returns the armored signature text.
fn sign(r: &Role, payload: &[u8], namespace: &str, dir: &std::path::Path) -> String {
    let p = dir.join(format!("payload-{}", hex::encode(&r.raw[..4])));
    std::fs::write(&p, payload).unwrap();
    let _ = std::fs::remove_file(p.with_extension("sig"));
    let ok = Command::new("ssh-keygen")
        .args(["-q", "-Y", "sign", "-n", namespace, "-f"])
        .arg(&r.key)
        .arg(&p)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success());
    let sig_path = std::path::PathBuf::from(format!("{}.sig", p.display()));
    std::fs::read_to_string(sig_path).unwrap()
}

fn load_with(
    dir: &std::path::Path,
    bytes: &[u8],
    blocks: &[&str],
    auth: &GovAuthority,
) -> Result<Roster, RosterError> {
    let sp = dir.join("bundle.sig");
    std::fs::write(&sp, blocks.concat()).unwrap();
    load_bytes_with_authority(bytes, &sp, auth, ESCROW, None)
}

#[test]
fn a_roster_needs_two_distinct_roles_of_three() {
    if unavailable() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let roles: Vec<Role> = (1..=3)
        .map(|i| role(d.path(), &format!("gov-role-{i}")))
        .collect();
    let foreign = role(d.path(), "not-a-role");
    let auth = GovAuthority::new(roles.iter().map(|r| r.raw).collect(), 2).unwrap();
    let bytes = roster(7);
    let s: Vec<String> = roles
        .iter()
        .map(|r| sign(r, &bytes, ROSTER_NAMESPACE, d.path()))
        .collect();
    let sf = sign(&foreign, &bytes, ROSTER_NAMESPACE, d.path());

    // Positive cases first (a hollow always-Err verifier would pass every refusal below).
    for (a, b) in [(0, 1), (0, 2), (1, 2), (2, 0)] {
        let r = load_with(d.path(), &bytes, &[s[a].as_str(), s[b].as_str()], &auth)
            .unwrap_or_else(|e| panic!("roles {} + {} must load: {e:?}", a + 1, b + 1));
        assert_eq!(r.version, 7);
    }
    assert!(load_with(
        d.path(),
        &bytes,
        &[s[0].as_str(), s[1].as_str(), s[2].as_str()],
        &auth
    )
    .is_ok());

    // 0 signatures.
    assert!(load_with(d.path(), &bytes, &[], &auth).is_err(), "0 roles");
    // 1 signature.
    for (i, one) in s.iter().enumerate() {
        assert!(
            load_with(d.path(), &bytes, &[one.as_str()], &auth).is_err(),
            "role {} alone",
            i + 1
        );
    }
    // The same role twice.
    assert!(
        load_with(d.path(), &bytes, &[s[0].as_str(), s[0].as_str()], &auth).is_err(),
        "the same role twice"
    );
    // One role + a foreign key (and the foreign key does not spoil only when absent).
    assert!(
        load_with(d.path(), &bytes, &[s[0].as_str(), sf.as_str()], &auth).is_err(),
        "one role + a foreign key"
    );
    assert!(
        load_with(
            d.path(),
            &bytes,
            &[s[0].as_str(), s[1].as_str(), sf.as_str()],
            &auth
        )
        .is_err(),
        "a foreign block refuses the whole bundle"
    );
    // Two roles over a DIFFERENT roster; one role here + one over another roster.
    let other = roster(8);
    let o0 = sign(&roles[0], &other, ROSTER_NAMESPACE, d.path());
    let o1 = sign(&roles[1], &other, ROSTER_NAMESPACE, d.path());
    assert!(
        load_with(d.path(), &bytes, &[o0.as_str(), o1.as_str()], &auth).is_err(),
        "two roles over another roster"
    );
    assert!(
        load_with(d.path(), &bytes, &[s[2].as_str(), o1.as_str()], &auth).is_err(),
        "one role here + one over another roster"
    );
    // A role signature in another namespace.
    let ns = sign(&roles[1], &bytes, "phoenix-roster", d.path());
    assert!(
        load_with(d.path(), &bytes, &[s[0].as_str(), ns.as_str()], &auth).is_err(),
        "another namespace"
    );
    // Junk between blocks.
    assert!(
        load_with(
            d.path(),
            &bytes,
            &[s[0].as_str(), "junk\n", s[1].as_str()],
            &auth
        )
        .is_err(),
        "junk in the bundle"
    );
}

/// The baked authority is what `load_baked` uses: a bundle of TEST role keys never loads through it.
#[test]
fn load_baked_refuses_a_bundle_of_test_roles() {
    if unavailable() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let roles: Vec<Role> = (1..=3)
        .map(|i| role(d.path(), &format!("gov-role-{i}")))
        .collect();
    let bytes = roster(7);
    let rp = d.path().join("cluster_roster.v7.toml");
    std::fs::write(&rp, &bytes).unwrap();
    let sp = d.path().join("cluster_roster.v7.toml.sig");
    let all: String = roles
        .iter()
        .map(|r| sign(r, &bytes, ROSTER_NAMESPACE, d.path()))
        .collect();
    std::fs::write(&sp, all).unwrap();
    assert!(load_baked(&rp, &sp, None, ESCROW, None).is_err());
}

/// The SIM harness test roles (`gov_authority_sim_test.h`: three PUBLIC keys at threshold 2) through the
/// operator wrapper: `gov-roles.sh sign-roster` per role, `combine-roster`, then the loader under that
/// authority. Full-capture break-test: one role (k - 1), the same role twice, one role + a foreign key and
/// one role twice + a foreign key are refused; two distinct roles load.
#[test]
fn sim_test_roles_through_gov_roles_sh() {
    use base64::Engine;
    use ed25519_dalek::SigningKey;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    if unavailable() {
        return;
    }
    fn ssh_str(out: &mut Vec<u8>, b: &[u8]) {
        out.extend_from_slice(&(b.len() as u32).to_be_bytes());
        out.extend_from_slice(b);
    }
    // A role dir as `gov-roles.sh init` lays it out, for a key derived from a PUBLIC string.
    let make = |base: &std::path::Path, name: &str, label: &str| -> (std::path::PathBuf, Role) {
        let seed: [u8; 32] = Sha256::digest(label.as_bytes()).into();
        let pk = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        let mut pubblob = Vec::new();
        ssh_str(&mut pubblob, b"ssh-ed25519");
        ssh_str(&mut pubblob, &pk);
        let mut sec = vec![9u8; 8];
        ssh_str(&mut sec, b"ssh-ed25519");
        ssh_str(&mut sec, &pk);
        ssh_str(&mut sec, &[seed.as_slice(), pk.as_slice()].concat());
        ssh_str(&mut sec, name.as_bytes());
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
        let b64 = base64::engine::general_purpose::STANDARD;
        let d = base.join(name);
        std::fs::create_dir_all(&d).unwrap();
        let key = d.join("gov-role.key");
        let body: Vec<String> = b64
            .encode(&blob)
            .as_bytes()
            .chunks(70)
            .map(|c| String::from_utf8(c.to_vec()).unwrap())
            .collect();
        std::fs::write(
            &key,
            format!(
                "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
                body.join("\n")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(
            d.join("gov-role.key.pub"),
            format!("ssh-ed25519 {} {name}\n", b64.encode(&pubblob)),
        )
        .unwrap();
        (d, Role { key, raw: pk })
    };
    let d = tempfile::tempdir().unwrap();
    let roles: Vec<(std::path::PathBuf, Role)> = (1..=3)
        .map(|i| {
            make(
                d.path(),
                &format!("gov-role-{i}"),
                &format!("PERP SIM HARNESS GOVERNANCE ROLE {i} - PUBLIC, NOT A REAL KEY"),
            )
        })
        .collect();
    let (_, foreign) = make(
        d.path(),
        "not-a-role",
        "PERP SIM HARNESS - NOT A GOVERNANCE ROLE - PUBLIC, NOT A REAL KEY",
    );
    // The keys the enclave SIM build bakes (gov_authority_sim_test.h), at its threshold.
    let pinned = [
        "07c243cb861ec5a736182cfa811390feb5a93e77d387f793c50a98e587c07554",
        "9f76eb05d1390d94fae4d580e5376be34db4d42935b25c8469921466f3df9ba5",
        "7d5ca002c2301c72286be8e5ff4cf5277f7662d48e60a252fa5eb6486736c6b7",
    ];
    for (i, (_, r)) in roles.iter().enumerate() {
        assert_eq!(hex::encode(r.raw), pinned[i], "SIM role {}", i + 1);
    }
    let auth = GovAuthority::new(roles.iter().map(|(_, r)| r.raw).collect(), 2).unwrap();

    let bytes = roster(7);
    let rp = d.path().join("cluster_roster.v7.toml");
    std::fs::write(&rp, &bytes).unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/gov-roles.sh");
    let wrap = |args: &[&std::ffi::OsStr]| {
        let o = Command::new("bash")
            .arg(&script)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "gov-roles.sh {args:?}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    };
    let sign_role = |i: usize| {
        wrap(&[
            "sign-roster".as_ref(),
            "--role-dir".as_ref(),
            roles[i].0.as_os_str(),
            "--roster".as_ref(),
            rp.as_os_str(),
        ])
    };
    let combined = || {
        wrap(&[
            "combine-roster".as_ref(),
            "--roster".as_ref(),
            rp.as_os_str(),
        ]);
        load_bytes_with_authority(
            &bytes,
            &d.path().join("cluster_roster.v7.toml.sig"),
            &auth,
            ESCROW,
            None,
        )
    };
    let block = |i: usize| {
        std::fs::read_to_string(
            d.path()
                .join(format!("cluster_roster.v7.toml.gov-role-{}.rolesig", i + 1)),
        )
        .unwrap()
    };

    // Role 1 only, through the wrapper: k - 1.
    sign_role(0);
    assert!(combined().is_err(), "role 1 alone (k-1) must not load");
    let s1 = block(0);
    let sf = sign(&foreign, &bytes, ROSTER_NAMESPACE, d.path());
    assert!(
        load_with(d.path(), &bytes, &[s1.as_str(), s1.as_str()], &auth).is_err(),
        "the same role twice"
    );
    // Roles 1 + 2 through the wrapper: loads.
    sign_role(1);
    let r = combined().unwrap_or_else(|e| panic!("roles 1 + 2 must load: {e:?}"));
    assert_eq!(r.version, 7);
    let s2 = block(1);
    assert!(
        load_with(d.path(), &bytes, &[s2.as_str(), sf.as_str()], &auth).is_err(),
        "role 2 + a foreign key"
    );
    sign_role(2);
    let s3 = block(2);
    assert!(
        load_with(
            d.path(),
            &bytes,
            &[s3.as_str(), s3.as_str(), sf.as_str()],
            &auth
        )
        .is_err(),
        "role 3 twice + a foreign key"
    );
    assert!(combined().is_ok(), "all three roles load");
    assert!(
        load_with(d.path(), &bytes, &[s3.as_str(), s2.as_str()], &auth).is_ok(),
        "roles 3 + 2 load in any order"
    );
}
