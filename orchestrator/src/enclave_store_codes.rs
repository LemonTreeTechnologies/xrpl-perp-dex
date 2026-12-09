//! The enclave's incremental sealed-state store codes (`perp_state_manifest.h`, -230..-241), named
//! once here and used by every place that classifies an enclave return: the Path-A routes
//! (`path_a_http_client`), the log routes (`log_client::LogOutcome`) and the attested clock
//! (`attested_clock::classify_clock_rc`), whose advance returns a failed save's code as is.
//!
//! Values mirror the enclave header; the test below pins each one to its literal.

/// What the code means for whoever called the enclave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreClass {
    /// A save aborted before its commit point: nothing the committed manifest references moved.
    /// The same call may be retried.
    SaveAborted,
    /// The enclave refuses every later save until it is restarted (or until a load adopts the
    /// state on disk). Retrying does not help; an operator restarts the enclave.
    SaveLatched,
    /// The state on disk does not load. Nothing is repaired by a retry; an operator reads the
    /// enclave log and the accounts dir.
    LoadRefused,
    /// A Path-A import into a directory that already holds a manifest: refused, nothing deleted.
    ImportRefused,
}

/// One store code: its enclave name, meaning, class and the operator's next step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreCode {
    pub code: i64,
    pub name: &'static str,
    pub meaning: &'static str,
    pub class: StoreClass,
    pub next_step: &'static str,
}

const LOAD_STEP: &str = "the sealed state does not load as it is: do not retry and do not delete \
                         files; read the enclave log and the accounts dir, then decide on a state \
                         transfer or a restore";

/// The table, in code order.
pub const STORE_CODES: &[StoreCode] = &[
    StoreCode {
        code: -230,
        name: "PERP_LOAD_ERR_MANIFEST_CHUNK_GONE",
        meaning: "the manifest references a slot file that is absent",
        class: StoreClass::LoadRefused,
        next_step: LOAD_STEP,
    },
    StoreCode {
        code: -231,
        name: "PERP_LOAD_ERR_MANIFEST_STAMP_MISMATCH",
        meaning: "a chunk's sealed AAD does not name the manifest's entry",
        class: StoreClass::LoadRefused,
        next_step: LOAD_STEP,
    },
    StoreCode {
        code: -232,
        name: "PERP_LOAD_ERR_MANIFEST_HASH_MISMATCH",
        meaning: "a chunk's plaintext does not hash to the manifest's hash",
        class: StoreClass::LoadRefused,
        next_step: LOAD_STEP,
    },
    StoreCode {
        code: -233,
        name: "PERP_LOAD_ERR_MANIFEST_TABLE_BAD",
        meaning: "the manifest does not decode to this build's table",
        class: StoreClass::LoadRefused,
        next_step: LOAD_STEP,
    },
    StoreCode {
        code: -234,
        name: "PERP_LOAD_ERR_SLOTS_WITHOUT_MANIFEST",
        meaning: "state files on disk but no manifest and no legacy meta",
        class: StoreClass::LoadRefused,
        next_step: LOAD_STEP,
    },
    StoreCode {
        code: -235,
        name: "PERP_SAVE_ERR_UNCERTAIN",
        meaning: "the manifest rename or its directory sync failed: the save outcome is unknown \
                  and no further save runs until restart",
        class: StoreClass::SaveLatched,
        next_step: "restart the enclave (its load decides which manifest holds); a retry \
                    without a restart is refused",
    },
    StoreCode {
        code: -236,
        name: "PATH_A_ERR_IMPORT_MANIFEST_PRESENT",
        meaning: "Path-A import into a directory that already holds a manifest",
        class: StoreClass::ImportRefused,
        next_step: "NEW's accounts dir is not empty: the import refused and deleted nothing. \
                    Reset the NEW dir (stop NEW, clear its accounts dir as the dry-run reset \
                    does, restart it empty), then run the ceremony again",
    },
    StoreCode {
        code: -237,
        name: "PERP_SAVE_ERR_WRITE",
        meaning: "a chunk or manifest seal or write failed before the commit point (clean abort)",
        class: StoreClass::SaveAborted,
        next_step: "nothing committed moved; retry, and check the disk if it repeats",
    },
    StoreCode {
        code: -238,
        name: "PERP_SAVE_ERR_SYNC",
        meaning: "making the written bytes durable failed before the commit point (clean abort)",
        class: StoreClass::SaveAborted,
        next_step: "nothing committed moved; retry, and check the disk if it repeats",
    },
    StoreCode {
        code: -239,
        name: "PERP_SAVE_ERR_STATE_UNKNOWN",
        meaning: "the first save of a session found state on disk this enclave did not load",
        class: StoreClass::SaveLatched,
        next_step: "restart the enclave so its load adopts the state on disk; saves refuse \
                    until then",
    },
    StoreCode {
        code: -240,
        name: "PERP_LOAD_ERR_MANIFEST_UNSEAL",
        meaning: "the manifest does not unseal (another MRENCLAVE, or corrupt)",
        class: StoreClass::LoadRefused,
        next_step: LOAD_STEP,
    },
    StoreCode {
        code: -241,
        name: "PERP_LOAD_ERR_MANIFEST_IO",
        meaning: "a host read failed while loading the manifest set",
        class: StoreClass::LoadRefused,
        next_step: "a host read failed: check the disk and the accounts dir permissions, then \
                    retry; if it repeats, treat it as a load refusal",
    },
];

/// The store code `code`, if it is one.
pub fn lookup(code: i64) -> Option<&'static StoreCode> {
    STORE_CODES.iter().find(|c| c.code == code)
}

/// One line an operator reads: name, meaning, next step.
pub fn hint(code: i64) -> Option<String> {
    lookup(code).map(|c| format!("{} ({}): {}", c.name, c.meaning, c.next_step))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinned to the enclave header's literals (`perp_state_manifest.h`), not to the table itself.
    #[test]
    fn the_codes_are_the_enclave_header_values() {
        let want: &[(i64, &str)] = &[
            (-230, "PERP_LOAD_ERR_MANIFEST_CHUNK_GONE"),
            (-231, "PERP_LOAD_ERR_MANIFEST_STAMP_MISMATCH"),
            (-232, "PERP_LOAD_ERR_MANIFEST_HASH_MISMATCH"),
            (-233, "PERP_LOAD_ERR_MANIFEST_TABLE_BAD"),
            (-234, "PERP_LOAD_ERR_SLOTS_WITHOUT_MANIFEST"),
            (-235, "PERP_SAVE_ERR_UNCERTAIN"),
            (-236, "PATH_A_ERR_IMPORT_MANIFEST_PRESENT"),
            (-237, "PERP_SAVE_ERR_WRITE"),
            (-238, "PERP_SAVE_ERR_SYNC"),
            (-239, "PERP_SAVE_ERR_STATE_UNKNOWN"),
            (-240, "PERP_LOAD_ERR_MANIFEST_UNSEAL"),
            (-241, "PERP_LOAD_ERR_MANIFEST_IO"),
        ];
        assert_eq!(STORE_CODES.len(), want.len());
        for (code, name) in want {
            assert_eq!(lookup(*code).map(|c| c.name), Some(*name), "{code}");
        }
        assert!(lookup(-229).is_none() && lookup(-242).is_none());
    }

    #[test]
    fn each_code_has_the_class_its_meaning_implies() {
        use StoreClass::*;
        for (code, class) in [
            (-230, LoadRefused),
            (-231, LoadRefused),
            (-232, LoadRefused),
            (-233, LoadRefused),
            (-234, LoadRefused),
            (-235, SaveLatched),
            (-236, ImportRefused),
            (-237, SaveAborted),
            (-238, SaveAborted),
            (-239, SaveLatched),
            (-240, LoadRefused),
            (-241, LoadRefused),
        ] {
            assert_eq!(lookup(code).unwrap().class, class, "{code}");
        }
        let h = hint(-236).unwrap();
        assert!(
            h.contains("Reset the NEW dir") && h.contains("deleted nothing"),
            "{h}"
        );
    }
}
