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
