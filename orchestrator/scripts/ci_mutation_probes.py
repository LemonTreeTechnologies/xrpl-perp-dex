#!/usr/bin/env python3
"""ci_mutation_probes.py — every guard in the log's cosign / witness / term-tie / abandon code
has a test that goes RED when the guard is removed.

A green suite proves nothing about a guard until the guard has been broken and the test that
covers it has been seen to fail, for the reason it names. This gate does that on every run:
for each row of MUTANTS below it

  1. applies the mutant (each anchor must occur exactly as often as the row says, else FAIL),
  2. checks the edit landed (the file differs and holds the mutant text),
  3. rebuilds the test binary (incremental, one target dir for the whole run),
  4. runs ONLY the named tests and requires EACH of them to FAIL with the named text in its
     panic output,
  5. restores the file byte-exact (finally + SIGINT/SIGTERM handler: a crash never leaves a
     mutant in place).

Before the first mutant it builds the unmutated tree once and runs every named test, which
must PASS: a test that is already red proves nothing under a mutant.

It FAILS if any mutant stays green, fails a named test for another reason (wrong text), does
not compile, has a missing or non-unique anchor, or if the git tree differs at the end from
the tree at the start.

    scripts/ci_mutation_probes.py              # the whole table
    scripts/ci_mutation_probes.py --self-test  # the gate is not vacuous (see self_test())
    scripts/ci_mutation_probes.py --only W3 P7 # a subset, by id
    scripts/ci_mutation_probes.py --shard 2/6  # every 6th row from the 2nd (CI matrix)
    scripts/ci_mutation_probes.py --list       # the table

Run from anywhere; paths resolve against this file. Needs `cargo` and `git`.
"""
import json
import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

ORCH = Path(__file__).resolve().parent.parent  # orchestrator/
TEST_TIMEOUT_S = 900

FOL = "src/log_follower.rs"
TT_SRC = "src/log_term_tie_tests.rs"
WIRE = "src/log_wire.rs"
NODE = "src/log_node.rs"

TT = "log_node::term_tie_tests::"
CO = TT + "cosign::"
SB = TT + "second_batch::"
AB = TT + "abandon::"
AL = TT + "abandon_loop::"
SD = TT + "step_down::"
REJ = "src/log_rejoin.rs"


def M(mid, origin, what, file, edits, tests):
    """One mutant. edits: [(old, new)] or [(old, new, count)]; every `old` must occur exactly
    `count` times (default 1). tests: {exact test path: text its panic output must contain}."""
    return {
        "id": mid,
        "origin": origin,
        "what": what,
        "file": file,
        "edits": [(e[0], e[1], e[2] if len(e) > 2 else 1) for e in edits],
        "tests": tests,
    }


# ---------------------------------------------------------------------------------------------
# The table. `origin` is the PR whose guard the row breaks.
# ---------------------------------------------------------------------------------------------
MUTANTS = [
    # ---- gen16: the leader's step-down over a stale, promised own head; the re-rejoin cadence ---
    M("E1", "gen16", "the step-down is off: a leader never yields over its own head", FOL,
      [("        self.abandon.short_rounds >= self.cfg.yield_after_short\n"
        "            && self.cosign_book.promised() == Some((seq, chain))",
        "        false\n            && self.abandon.short_rounds >= self.cfg.yield_after_short\n"
        "            && self.cosign_book.promised() == Some((seq, chain))")],
      {SD + "g11b_the_leader_steps_down_and_a_member_without_its_batch_builds_the_seq":
       "B yields leadership over its stale, promised, short head",
       SD + "the_step_down_needs_k_short_rounds_and_the_promise_over_this_head":
       "promised and short for K rounds"}),
    M("E2", "gen16", "the election input ignores the step-down (yielding still stands)", FOL,
      [("        self.halted.is_none() && !self.yields_leadership()\n",
        "        self.halted.is_none()\n")],
      {SD + "g11b_the_leader_steps_down_and_a_member_without_its_batch_builds_the_seq":
       "A leads after B stepped down"}),
    M("E3", "gen16", "the step-down without the promise (any short head yields)", FOL,
      [("        self.abandon.short_rounds >= self.cfg.yield_after_short\n"
        "            && self.cosign_book.promised() == Some((seq, chain))",
        "        self.abandon.short_rounds >= self.cfg.yield_after_short")],
      {SD + "the_step_down_needs_k_short_rounds_and_the_promise_over_this_head":
       "no promise: never"}),
    M("E4", "gen16", "the head-report server does not note the promise", NODE,
      [("                cosigns.note_promise(h);\n", "                let _ = h;\n")],
      {SD + "g11b_the_leader_steps_down_and_a_member_without_its_batch_builds_the_seq":
       "B yields leadership over its stale, promised, short head"}),
    M("E5", "gen16", "the re-rejoin is off: an accepted amnesic member waits the 60 s recheck", REJ,
      [("                        + if matches!(r, Round::Accepted { .. }) {\n"
        "                            self.off_recheck",
        "                        + if matches!(r, Round::Accepted { .. }) {\n"
        "                            self.recheck")],
      {"log_rejoin::tests::an_amnesic_member_keeps_rejoining_at_the_accepted_pace":
       "an amnesic member is rejoined at least every",
       "log_node::tests::the_loop_re_rejoins_an_amnesic_member_periodically":
       "an amnesic member is not re-rejoined"}),
    M("E6", "gen16", "the loop stops rejoining once one rejoin was accepted", NODE,
      [("                if f.halted().is_none() && (rejoiner.due(Instant::now()) || quiesced_probe) {",
        "                if f.halted().is_none() && !rejoin_accepted && (rejoiner.due(Instant::now()) || quiesced_probe) {")],
      {"log_node::tests::the_loop_re_rejoins_an_amnesic_member_periodically":
       "an amnesic member is not re-rejoined"}),
    # ---- #189: the amnesic status is exact; no view alarm at a retired batch ---------------
    M("A1", "#189", "the follow round's probe does not update the amnesic status", NODE,
      [("                            p.health.record_amnesic(!not_amnesic);\n", "")],
      {"log_node::tests::the_status_leaves_amnesia_right_after_an_accepted_round_that_ended_it":
       "the status still says amnesic"}),
    M("A2", "#189", "the follow round's probe clears the amnesic status whatever it saw", NODE,
      [("                            p.health.record_amnesic(!not_amnesic);\n",
        "                            p.health.record_amnesic(false);\n")],
      {"log_node::tests::the_status_never_leaves_amnesia_while_the_enclave_is_amnesic":
       "the status left amnesia while the enclave is amnesic"}),
    M("V1", "#189", "the view alarms are not quieted at a retired batch", NODE,
      [("        if views.made_by_retired(&e, retired) {",
        "        if false && views.made_by_retired(&e, retired) {")],
      {"log_node::tests::no_view_alarm_for_the_batch_a_retire_resolved":
       "a peer odd only by the retired batch raises no alarm"}),
    M("V2", "#189", "every view alarm is quieted (not only the retired batch's)", NODE,
      [("        if views.made_by_retired(&e, retired) {",
        "        if { let _ = &retired; !matches!(e, ViewEvent::Agreed { .. } | ViewEvent::SelfOdd { .. }) } {")],
      {"log_node::tests::a_view_difference_beside_a_retired_batch_still_alarms":
       "a genuine equivocation at another seq alarms"}),
    M("V3", "#189", "a split with any retired report is quieted (not only one the retired batch made)",
      "src/log_view.rs",
      [("                gone > 0 && best + missing + gone >= self.majority()",
        "                gone > 0 && (best + missing + gone >= self.majority() || true)")],
      {"log_view::tests::a_split_is_quieted_only_when_the_retired_batch_alone_made_it":
       "four other views split without the retired one"}),
    M("V4", "#189", "a NACKed batch is matched by its chain hash at any seq", FOL,
      [("        self.2.lock().is_ok_and(|b| b.contains(&(seq, *chain)))",
        "        let _ = seq;\n        self.2.lock().is_ok_and(|b| b.iter().any(|(_, c)| c == chain))")],
      {"log_node::tests::a_view_difference_beside_a_retired_batch_still_alarms":
       "the retired chain hash at another seq alarms"}),
    M("V5", "#189", "the NACK server does not note the batch its enclave NACKed", NODE,
      [("                    witnesses.note_nacked(seq, chain);\n", "                    let _ = (seq, chain);\n")],
      {"log_node::tests::the_nack_server_declines_a_batch_it_holds_a_witness_for":
       "the NACK server notes the batch its enclave NACKed"}),
    # ---- #187: the leader's share by cosign, the signing horizon, head report v5 -----------
    M("P1", "#187", "a member share is never noted as a witness (no cosign)", FOL,
      [("                    self.note_witness(&s);\n", "")],
      {CO + "with_cosign_the_leader_and_one_follower_certify_with_a_member_down":
       "three more batches certify"}),
    M("P2", "#187", "a stale cosign (-262) is retried instead of closed", FOL,
      [("                    entry.done = Some(rc::COSIGN_STALE);\n                    entry.witness = None;",
        "entry.next = now.checked_add(self.cfg.cert_sweep);")],
      {CO + "red_a_late_share_without_a_witness_stalls_the_seq": "asked once"}),
    M("P3", "#187", "a cosign refused as not-its-head / not-its-own is retried", FOL,
      [("                    entry.done = Some(c);\n                    entry.witness = None;\n"
        "                    self.cosign_status.state = \"refused\";",
        "self.cosign_status.state = \"refused\";")],
      {CO + "not_its_head_or_not_its_own_is_an_alarm_and_never_retried": "never asked again"}),
    M("P4", "#187", "a cosign refused as not-its-head / not-its-own raises no alarm", FOL,
      [("                    self.raise(Alarm::CosignRefused { seq, code: c });\n                }\n"
        "                Err(LogError::Enclave(_))\n                    if code == Some(rc::COSIGN_SELF)",
        "                }\n                Err(LogError::Enclave(_))\n"
        "                    if code == Some(rc::COSIGN_SELF)")],
      {CO + "not_its_head_or_not_its_own_is_an_alarm_and_never_retried": ":\n-257\n"}),
    M("P5", "#187", "a refused cosign witness is kept", FOL,
      [("                    let c = code.unwrap_or_default();\n                    entry.witness = None;\n"
        "                    self.cosign_status.state = \"waiting\";",
        "                    let c = code.unwrap_or_default();\n"
        "                    self.cosign_status.state = \"waiting\";")],
      {CO + "a_refused_witness_is_dropped_and_the_next_share_is_used": "no witness, no call"}),
    M("P6", "#187", "a cosign call that did not run is retried with no backoff", FOL,
      [("                    entry.next = now.checked_add(self.cfg.cert_sweep);\n"
        "                    self.cosign_status.state = \"retrying\";",
        "                    self.cosign_status.state = \"retrying\";")],
      {CO + "a_call_that_did_not_run_is_retried_after_the_period": "not before the period"}),
    M("P7", "#187", "a horizon refusal is not lifted by a certificate", FOL,
      [("    code == crate::log_client::rc::STALE || code == crate::log_client::rc::HORIZON\n",
        "    code == crate::log_client::rc::STALE\n")],
      {CO + "inside_its_horizon_a_member_catches_up_with_a_certificate":
       "inside the signing horizon"}),
    M("P8", "#187", "a head this node signed keeps getting abandon rounds", FOL,
      [("        if self.abandon_signed == Some((head.seq, head.chain_hash))\n            || self.own_shares.contains_key(&head.seq)\n        {",
        "        if false {")],
      {CO + "a_signed_head_is_never_retired_and_not_asked_about_again": "no member asked again"}),
    M("P9", "#187", "a certificate over another chain is stored", FOL,
      [("                    if r.chain_hash != chain {",
        "                    if false && r.chain_hash != chain {")],
      {SB + "a_holder_of_one_batch_never_stores_a_certificate_from_anothers_shares":
       "stores a certificate at 3 beside the quorate batch"}),
    M("P10", "#187", "the configured own key is ignored", FOL,
      [("    pub fn set_own_key(&mut self, key: [u8; 33]) {\n        self.own_key = Some(key);",
        "    pub fn set_own_key(&mut self, key: [u8; 33]) {\n        let _ = key;")],
      {CO + "after_a_process_restart_the_leader_cosigns_its_stored_head": "with key true"}),
    M("P11", "#187", "a v5 head report is refused", "src/log_transport.rs",
      [("        || n == HEAD_REPORT_LEN_V5\n", "")],
      {"log_transport::tests::head_reports_round_trip_and_bad_shapes_are_refused": "243 bytes"}),
    M("W1", "#187", "no relay of the leader's share on a stale cosign", FOL,
      [("                    self.relay_share(net, &rec, &w, &share).await;\n", "")],
      {CO + "a_late_share_certifies_through_the_witness": "relayed: 0,"}),
    M("W2", "#187", "a peer share is not noted as a witness", FOL,
      [("                    self.note_peer_share(&s);\n", "")],
      {CO + "a_late_share_certifies_through_the_witness": "C holds a witness"}),
    M("W3", "#187", "this node's own share is taken as its witness", FOL,
      [("        if Some(s.pubkey) == self.own_key {\n            return;\n        }\n        // gen15 G6 (O2)",
        "        if false {\n            return;\n        }\n        // gen15 G6 (O2)")],
      {CO + "its_own_share_is_never_its_witness": "its own share is no witness"}),
    M("W4", "#187", "the follow step never applies on a witness", FOL,
      [("            // another member over this exact batch (never this node's own), and signed\n"
        "            if matches!",
        "            // another member over this exact batch (never this node's own), and signed\n"
        "            if false && matches!")],
      {CO + "a_late_share_certifies_through_the_witness": "right: Applied { seq: 3 }",
       CO + "a_held_witness_is_not_pre_empted_by_a_nack": "right: Applied { seq: 3 }"}),
    M("W5", "#187", "a refused witness is kept", FOL,
      [("                self.drop_witness(seq, chain, Some(&w.pubkey));\n", "")],
      {CO + "a_refused_witness_is_an_alarm_or_waits":
       "Enclave(Refused(-264))\n  left: true\n right: false"}),
    M("W6", "#187", "a refused witness raises no alarm", FOL,
      [("                self.drop_witness(seq, chain, Some(&w.pubkey));\n"
        "                self.raise(Alarm::WitnessRefused { seq, code: c });",
        "                self.drop_witness(seq, chain, Some(&w.pubkey));")],
      {CO + "a_refused_witness_is_an_alarm_or_waits":
       "Enclave(Refused(-264))\n  left: false\n right: true"}),
    M("W7", "#187", "a witness refused as NACK-signed is not dropped", FOL,
      [("                            self.on_witness_refused(n, &rec.chain_hash, &w, "
        "&LogError::Enclave(o));\n", "")],
      {CO + "a_nack_signed_before_the_share_is_an_alarm_and_not_retried": "code: rc::LOG_REFUSED"}),
    M("W8", "#187", "a NACK is not declined while a witness is held", FOL,
      [("        let held = self.holds_for(batch);", "        let held = false && self.holds_for(batch);")],
      {CO + "a_held_witness_is_not_pre_empted_by_a_nack": "nacks_collected: 1, nacks_needed: 2"}),
    M("W9", "#187", "the NACK server ignores the witness book", NODE,
      [("        if witnesses.declines_nack(&a.req.batch) {",
        "        if false && witnesses.declines_nack(&a.req.batch) {")],
      {"log_node::tests::the_nack_server_declines_a_batch_it_holds_a_witness_for": "held: declined"}),
    M("W10", "#187", "the witness book is not pruned after an apply", FOL,
      [("        self.witness_book.keep_above(anchor);\n", "")],
      {CO + "a_late_share_certifies_through_the_witness": "applied: no longer a witness"}),
    M("W11", "#187", "the witness is not sent to the enclave", "src/log_client.rs",
      [("            body[\"witness\"] = json!(hex::encode(w));\n", "")],
      {"log_client::tests::routes_carry_the_wire_contract_and_typed_refusals":
       'right: (Some("e1e2"), Some(""))'}),
    M("W12", "#187", "a horizon refusal drops the witness", FOL,
      [("            _ => tracing::info!(seq, \"log: witnessed apply not done yet: {e}\"),",
        "            _ => self.drop_witness(seq, chain, None),")],
      {CO + "a_refused_witness_is_an_alarm_or_waits":
       "Enclave(Transient(-260))\n  left: false\n right: true"}),
    M("W13", "#187", "the adopt path never applies on a witness", FOL,
      [("            // #282 (b): stale, no certificate: on another member's share over it\n"
        "            if matches!",
        "            // #282 (b): stale, no certificate: on another member's share over it\n"
        "            if false && matches!")],
      {CO + "a_new_producer_adopts_the_stale_batch_on_its_witness": "Adopted"}),
    # gen15 G6: the tie liveness (O1 / O2 / O3), R1 and the promise in the model enclave
    M("G1", "gen15", "O1 off: a view minority at an unsigned own head halts (sticky)", FOL,
      [("                if !self.own_shares.contains_key(&seq) {\n                    // gen15 G6 (O1)",
        "                if false {\n                    // gen15 G6 (O1)")],
      {"log_follower::tests::a_view_minority_without_an_orphan_proof_at_an_unsigned_own_head_does_not_halt":
       "O1: an unsigned odd head is not halted"}),
    M("G2", "gen15", "O1 too wide: a view minority at a SIGNED own head no longer halts", FOL,
      [("                if !self.own_shares.contains_key(&seq) {\n                    // gen15 G6 (O1)",
        "                if true {\n                    // gen15 G6 (O1)")],
      {"log_follower::tests::a_view_minority_at_a_signed_own_head_still_halts_after_cert_sweep":
       "O1: a signed odd head still halts"}),
    M("G3", "gen15", "O2 off: a share over a competing batch at the head seq is dropped", FOL,
      [("        if s.seq < anchor || (s.seq == anchor && !competing_at_head) {",
        "        if s.seq <= anchor {")],
      {CO + "o2_a_share_over_a_competing_batch_at_its_head_seq_is_kept_as_a_witness":
       "A holds B's share over the competing Y at its head seq"}),
    M("G4", "gen15", "O3 off: a head this node shared still gets NACK rounds", FOL,
      [("        if self.abandon_signed == Some((head.seq, head.chain_hash))\n            || self.own_shares.contains_key(&head.seq)\n        {",
        "        if self.abandon_signed == Some((head.seq, head.chain_hash)) {")],
      {CO + "o3_a_head_this_node_shared_gets_no_abandon_round": "B holds its own share over its head"}),
    M("G5", "gen15", "R1 reversed: the head report (and its promise) before the held cosigns", NODE,
      [("    for p in cosigns.pending() {",
        "    let early = enclave.head_report(challenge).await;\n    for p in cosigns.pending() {"),
       ("    match enclave.head_report(challenge).await {", "    match early {")],
      {CO + "r1_a_held_share_is_cosigned_before_a_head_report_can_promise":
       "MAY_SIGN 1: X was cosigned before the report"}),
    M("G6", "gen15", "R1: the follower never publishes its pending cosigns to the book", FOL,
      [("        self.cosign_book.replace(m);", "        let _ = m;")],
      {CO + "r1_a_held_share_is_cosigned_before_a_head_report_can_promise": "B's share is held for A's cosign"}),
    M("G7", "gen15", "model enclave: the promise is not kept (a promised head is cosigned)", TT_SRC,
      [("        if st.promised.contains(&(seq, chain)) {\n            return Err(rc::COSIGN_STALE);",
        "        if false {\n            return Err(rc::COSIGN_STALE);")],
      {CO + "red_without_r1_the_report_promises_first_and_the_cosign_is_refused": "left: (\"cosigned\""}),
    M("M1", "#187", "model enclave: its own share accepted as a witness", TT_SRC,
      [("                Some(k) if k == self.me => return Err(err(rc::WITNESS_SELF)),\n", "")],
      {CO + "the_model_enclave_refuses_each_witness_guard": "its own share"}),
    M("M2", "#187", "model enclave: an unverified share accepted as a witness", TT_SRC,
      [("                None => return Err(err(rc::BAD_SIG)),", "                None => {}")],
      {CO + "the_model_enclave_refuses_each_witness_guard": "another view"}),
    M("M3", "#187", "model enclave: a witness accepted beside a certificate", TT_SRC,
      [("        if i.witness.is_some() && !i.cert_bundle.is_empty() {",
        "        if false && i.witness.is_some() && !i.cert_bundle.is_empty() {")],
      {CO + "the_model_enclave_refuses_each_witness_guard": "with a certificate"}),
    M("M4", "#187", "model enclave: a witness accepted outside the horizon", TT_SRC,
      [("            if !in_horizon {\n                return Err(err(rc::HORIZON));\n            }\n"
        "            witnessed = true;",
        "            witnessed = true;")],
      {CO + "the_model_enclave_refuses_each_witness_guard": "outside the horizon"}),
    # ---- #185: a node's own share decides the seq; term ties; NACK / ABANDON; second batch --
    M("T1", "#185", "this node's own share no longer takes the seq", WIRE,
      [("            if !own {\n                return ShareOutcome::Conflict",
        "            if true {\n                return ShareOutcome::Conflict")],
      {"log_wire::tests::a_foreign_batch_seen_first_does_not_block_the_batch_this_node_applied":
       "left: Conflict { seq: 4 }\n right: Pending"}),
    # (T1 no longer reddens the second-batch cluster tests on this tree: with the leader's share
    # by cosign, C's own share is no longer needed to certify there. The unit test pins it.)
    M("T2", "#185", "a peer share takes the seq (own-share path for everyone)", WIRE,
      [("            if !own {\n                return ShareOutcome::Conflict",
        "            if false {\n                return ShareOutcome::Conflict")],
      {"log_wire::tests::a_foreign_batch_seen_first_does_not_block_the_batch_this_node_applied":
       "left: Pending\n right: Conflict { seq: 4 }",
       "log_wire::tests::a_share_for_another_chain_at_the_same_seq_is_a_conflict_not_a_vote":
       "left: Pending\n right: Conflict { seq: 4 }"}),
    M("T3", "#185", "batch copies are tried lowest term first", FOL,
      [("crate::log_store::batch_term(&b.batch).cmp(&crate::log_store::batch_term(&a.batch))",
        "crate::log_store::batch_term(&a.batch).cmp(&crate::log_store::batch_term(&b.batch))"),
       ("got.sort_by(|a, b| b.2.cmp(&a.2));", "got.sort_by(|a, b| a.2.cmp(&b.2));")],
      {TT + "a_lower_term_batch_cannot_win_over_a_higher_term_one": "the higher term's batch"}),
    M("T4", "#185", "the follower never tries to abandon", FOL,
      [("    ) -> bool {\n        if self.halted.is_some() {\n            return false;\n        }\n"
        "        let Ok(head) = enclave.head().await else {",
        "    ) -> bool {\n        if true {\n            return false;\n        }\n"
        "        let Ok(head) = enclave.head().await else {")],
      {AB + "a_permanent_tie_is_retired_and_the_cluster_converges": "B retires its N"}),
    M("T5", "#185", "the node loop never calls try_abandon", NODE,
      [("                    if f.try_abandon(p.enclave, p.net, Instant::now()).await {",
        "                    if false && f.try_abandon(p.enclave, p.net, Instant::now()).await {")],
      {AL + "the_node_loop_retires_a_permanent_tie_and_converges": "a holder retires its batch"}),
    M("T6", "#185", "the abandon window is halved", FOL,
      [("if now.saturating_duration_since(since) < self.cfg.abandon_after {",
        "if now.saturating_duration_since(since) < self.cfg.abandon_after / 2 {")],
      {AB + "nothing_is_asked_before_twice_the_window": "!try_abandon_at"}),
    M("T7", "#185", "abandon rounds are not paced", FOL,
      [("        if self.abandon_next.is_some_and(|t| now < t) {\n            return false;\n        }",
        "        if false && self.abandon_next.is_some_and(|t| now < t) {\n            return false;\n        }")],
      {AB + "one_nack_is_not_enough": "not before the retry",
       AL + "a_lagging_enclave_clock_is_retried_at_the_pace_without_alarms_until_it_passes":
       "does not spin"}),
    M("T8", "#185", "each member is asked twice per abandon round", FOL,
      [("            match net.nack(p, req.clone()).await {",
        "            let _ = net.nack(p, req.clone()).await;\n            match net.nack(p, req.clone()).await {")],
      {AL + "a_lagging_enclave_clock_is_retried_at_the_pace_without_alarms_until_it_passes":
       "two asks per round"}),
    M("T9", "#185", "the state-transfer retry has no backoff", NODE,
      [("xfer_next = Instant::now() + x.retry;", "xfer_next = Instant::now();", 2),
       ("xfer_next = Instant::now() + x.backoff;", "xfer_next = Instant::now();")],
      {AL + "after_an_abandon_with_no_certified_member_up_it_stays_fenced_and_recovers_when_one_returns":
       "at its backoff, not a spin"}),
    M("T10", "#185", "a fenced node is not repaired", FOL,
      [("c == rc::DIVERGED || c == rc::FENCED ||", "c == rc::DIVERGED ||")],
      {AL + "killed_between_the_abandon_and_the_move_aside_it_recovers_on_restart":
       "the restarted node is repaired by the state transfer",
       AL + "killed_after_the_move_aside_before_the_transfer_it_recovers_on_restart":
       "a holder retires its batch and starts a transfer",
       AB + "a_permanent_tie_is_retired_and_the_cluster_converges":
       "a fresh N is certified and every node is past it"}),
    M("T11", "#185", "a diverged node is not repaired", FOL,
      [("Some(c) if c == rc::DIVERGED || c == rc::FENCED", "Some(c) if c == rc::FENCED")],
      {TT + "live_tie_at_one_seq_certifies_the_higher_term_and_reinstalls_the_orphan":
       "A is reinstalled"}),
    M("T12", "#185", "model enclave: no T-ACK (a stale batch is applied and signed)", TT_SRC,
      [("        let live = self.now_ms().saturating_sub(t) <= lag;\n",
        "        let live = self.now_ms().saturating_sub(t) <= lag || true;\n")],
      {AB + "a_permanent_tie_is_retired_and_the_cluster_converges": "B retires its N",
       SB + "a_batch_past_the_live_window_gains_no_signature_without_a_certificate":
       "right: Err(Transient(-68))"}),
    M("T13", "#185", "model enclave: more than one apply per seq", TT_SRC,
      [("        if seq <= st.seq {\n            return Err(err(rc::ALREADY_APPLIED));\n        }\n"
        "        if seq != st.seq + 1 {\n            return Err(err(rc::GAP));\n        }",
        "        let rollback = seq == st.seq && chain != st.chain;\n"
        "        if seq <= st.seq && !rollback {\n            return Err(err(rc::ALREADY_APPLIED));\n        }\n"
        "        if seq != st.seq + 1 && !rollback {\n            return Err(err(rc::GAP));\n        }\n"
        "        if rollback {\n            st.chain = prev;\n        }")],
      {SB + "a_member_at_n_never_applies_a_higher_term_leaders_second_batch_at_n":
       "right: Err(AlreadyApplied)",
       SB + "a_retired_batch_fed_again_is_never_applied": "right: Err(AlreadyApplied)"}),
    M("T14", "#185", "model enclave: the refusal record is ignored", TT_SRC,
      [("        if st.refusals.contains_key(&(seq, chain)) {",
        "        if false && st.refusals.contains_key(&(seq, chain)) {")],
      {SB + "a_retired_batch_fed_again_is_never_applied": "right: Err(Refused(-242))",
       AB + "a_nacked_copy_is_skipped_without_an_alarm":
       'right: Wait("only a retired batch at the next seq")'}),
    M("T15", "#185", "model enclave: the batch signature is not checked", TT_SRC,
      [("        if batch_signer(i.sig_bundle, &chain).is_none() {\n            return Err(err(rc::BAD_SIG));",
        "        if false && batch_signer(i.sig_bundle, &chain).is_none() {\n"
        "            return Err(err(rc::BAD_SIG));")],
      {SB + "a_member_at_n_never_applies_a_higher_term_leaders_second_batch_at_n":
       "right: Err(Transient(-67))",
       TT + "a_forged_term_or_a_non_member_cannot_steer_the_choice":
       "the genuine batch, not the forged term"}),
    M("T16", "#185", "the share collector's check_applied gate is removed", FOL,
      [("                if enclave\n                    .check_applied(seq, term, &chain, &view, &bundle, true)\n"
        "                    .await\n                    .is_err()\n                {",
        "                if false\n                    && enclave\n"
        "                        .check_applied(seq, term, &chain, &view, &bundle, true)\n"
        "                        .await\n                        .is_err()\n                {")],
      {"log_follower::tests::a_certificate_is_stored_only_once_it_verifies_at_quorum": "right: None",
       "log_node::tests::a_slow_share_check_does_not_hold_inbound_and_no_unchecked_share_is_counted":
       "assertion failed: !quorum.is_empty()"}),
    M("T17", "#185", "an unverified share is counted (ShareCheck bypassed)", FOL,
      [("        Ok(()) => ShareCheck::Verified(CheckedShare(s)),\n        Err(_) => ShareCheck::Bad {",
        "        Ok(()) => ShareCheck::Verified(CheckedShare(s)),\n"
        "        Err(_) if true => ShareCheck::Verified(CheckedShare(s)),\n        Err(_) => ShareCheck::Bad {")],
      {"log_follower::tests::a_deferred_share_is_never_counted_until_the_enclave_checked_it":
       "a share that failed its check was counted",
       "log_follower::tests::a_share_the_enclave_rejects_is_an_alarm_and_is_not_counted":
       "right: [BadShare"}),
    M("T18", "#185", "an own share over a new chain keeps the old share map", WIRE,
      [("            *entry = (s.chain_hash, BTreeMap::new());", "            entry.0 = s.chain_hash;")],
      {"log_wire::tests::a_foreign_batch_seen_first_does_not_block_the_batch_this_node_applied":
       "left: Ready("}),
    M("T19", "#185", "the share collector mixes chains", WIRE,
      [("        if entry.0 != s.chain_hash {\n            if !own {",
        "        if false && entry.0 != s.chain_hash {\n            if !own {")],
      {"log_wire::tests::a_foreign_batch_seen_first_does_not_block_the_batch_this_node_applied":
       "left: Ready(",
       "log_wire::tests::a_share_for_another_chain_at_the_same_seq_is_a_conflict_not_a_vote":
       "left: Ready("}),
    # (T18 / T19 no longer redden the second-batch cluster tests on this tree, for the reason
    # given under T1; the log_wire unit tests pin them.)
    M("T20", "#185", "ShareCheck bypassed AND the check_applied gate removed", FOL,
      [("        Ok(()) => ShareCheck::Verified(CheckedShare(s)),\n        Err(_) => ShareCheck::Bad {",
        "        Ok(()) => ShareCheck::Verified(CheckedShare(s)),\n"
        "        Err(_) if true => ShareCheck::Verified(CheckedShare(s)),\n        Err(_) => ShareCheck::Bad {"),
       ("                if enclave\n                    .check_applied(seq, term, &chain, &view, &bundle, true)\n"
        "                    .await\n                    .is_err()\n                {",
        "                if false\n                    && enclave\n"
        "                        .check_applied(seq, term, &chain, &view, &bundle, true)\n"
        "                        .await\n                        .is_err()\n                {")],
      {SB + "a_forged_term_or_non_member_share_never_takes_a_members_place":
       "no certificate from it"}),
    M("T21", "#185", "model enclave: refusal record ignored AND no T-ACK", TT_SRC,
      [("        if st.refusals.contains_key(&(seq, chain)) {",
        "        if false && st.refusals.contains_key(&(seq, chain)) {"),
       ("        let live = self.now_ms().saturating_sub(t) <= lag;\n",
        "        let live = self.now_ms().saturating_sub(t) <= lag || true;\n")],
      {SB + "a_batch_past_the_live_window_gains_no_signature_without_a_certificate":
       "right: Err(Transient(-68))",
       SB + "a_retired_batch_fed_again_is_never_applied":
       "a member signed APPLIED for a batch it NACKed"}),
]


# ---------------------------------------------------------------------------------------------
# machinery
# ---------------------------------------------------------------------------------------------
class GateError(Exception):
    pass


_restore = {}  # path -> original bytes, while a mutant is in place


def _restore_all():
    for p, b in list(_restore.items()):
        p.write_bytes(b)
        del _restore[p]


def _on_signal(signum, _frame):
    _restore_all()
    sys.stderr.write(f"ci_mutation_probes: signal {signum}, sources restored\n")
    sys.exit(128 + signum)


def git_state():
    r = subprocess.run(["git", "status", "--porcelain=v1", "--untracked-files=all"],
                       cwd=ORCH, capture_output=True, text=True, check=True)
    return r.stdout


def build():
    """Incremental rebuild of the unit-test binary in the one target dir; returns its path."""
    # A mutant such as `if true { return false; }` leaves unreachable code behind: a warning,
    # which a job-wide RUSTFLAGS=-Dwarnings would turn into a build failure. Lints are the
    # business of the clippy step; here the flags are fixed so every build (local or CI) hashes
    # the same and the one target dir is reused from mutant to mutant.
    env = dict(os.environ, CARGO_INCREMENTAL="1", RUSTFLAGS="")
    r = subprocess.run(["cargo", "test", "--locked", "--no-run", "--message-format=json"],
                       cwd=ORCH, capture_output=True, text=True, env=env)
    exe = None
    for line in r.stdout.splitlines():
        try:
            m = json.loads(line)
        except ValueError:
            continue
        if (m.get("reason") == "compiler-artifact" and m.get("executable")
                and m["target"]["kind"] == ["bin"] and m["profile"]["test"]):
            exe = m["executable"]
    if r.returncode != 0 or not exe:
        errs = [json.loads(line)["message"]["rendered"] for line in r.stdout.splitlines()
                if '"reason":"compiler-message"' in line and '"level":"error"' in line]
        raise GateError("build failed:\n" + ("".join(errs) or r.stderr[-3000:]))
    return exe


def run_tests(exe, names):
    """Run exactly `names`; return ({name: 'ok'|'FAILED'|'missing'}, {name: failure output})."""
    threads = max(1, min(len(names), os.cpu_count() or 1))
    try:
        r = subprocess.run([exe, "--exact", "--test-threads", str(threads), *names],
                           cwd=ORCH, capture_output=True, text=True, timeout=TEST_TIMEOUT_S)
        out = r.stdout + r.stderr
    except subprocess.TimeoutExpired as e:
        out = (e.stdout or b"").decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or "")
        out += f"\n<<timeout after {TEST_TIMEOUT_S}s>>\n"
    status = {n: "missing" for n in names}
    for m in re.finditer(r"^test (\S+) \.\.\. (ok|FAILED)$", out, re.M):
        if m.group(1) in status:
            status[m.group(1)] = m.group(2)
    detail = {}
    for m in re.finditer(r"^---- (\S+) stdout ----\n(.*?)(?=^---- \S+ stdout ----|^failures:\n\s*\n|\Z)",
                         out, re.M | re.S):
        detail[m.group(1)] = m.group(2)
    if "<<timeout" in out:
        for n in names:
            if status[n] == "missing":
                status[n] = "TIMEOUT"
    return status, detail


def apply_mutant(mut):
    """Write the mutant; returns the path. Raises GateError on an anchor count mismatch or an
    edit that did not land. The original bytes are registered for restore BEFORE writing."""
    path = ORCH / mut["file"]
    orig = path.read_bytes()
    src = orig.decode()
    for old, new, count in mut["edits"]:
        n = src.count(old)
        if n != count:
            raise GateError(f"anchor occurs {n} times (want {count}) in {mut['file']}: {old[:80]!r}")
        src = src.replace(old, new)
    for _old, new, _count in mut["edits"]:
        if new and new not in src:
            raise GateError(f"mutant text not in {mut['file']} after the edit: {new[:80]!r}")
    if src.encode() == orig:
        raise GateError(f"edit did not change {mut['file']}")
    _restore[path] = orig
    path.write_bytes(src.encode())
    if path.read_bytes() != src.encode():
        raise GateError(f"edit did not land in {mut['file']}")
    return path


def probe(mut):
    """Apply, build, run, restore. Returns (red: bool, lines: [str]). red means EVERY named test
    failed with its named text; any other outcome is not red. GateError for anchor problems."""
    path = apply_mutant(mut)
    lines = []
    try:
        try:
            exe = build()
        except GateError as e:
            return False, [f"  does not compile: {str(e)[:1500]}"]
        status, detail = run_tests(exe, list(mut["tests"]))
        red = True
        for name, want in mut["tests"].items():
            st = status[name]
            text = detail.get(name, "")
            if st == "FAILED" and want in text:
                lines.append(f"  red   {name}  [{want}]")
                continue
            red = False
            panic = " | ".join(line for line in text.splitlines()
                               if "panicked" in line or "assert" in line or line.strip())[:600]
            if st == "FAILED":
                lines.append(f"  WRONG {name}: failed without {want!r}; got: {panic}")
            else:
                lines.append(f"  GREEN {name}: {st}")
        return red, lines
    finally:
        orig = _restore.pop(path)
        path.write_bytes(orig)
        if path.read_bytes() != orig:
            raise GateError(f"{mut['file']} not restored byte-exact")


def baseline(muts):
    exe = build()
    names = sorted({n for m in muts for n in m["tests"]})
    status, detail = run_tests(exe, names)
    bad = [n for n in names if status[n] != "ok"]
    for n in bad:
        print(f"  baseline {status[n]}: {n}\n{detail.get(n, '')[:800]}")
    if bad:
        raise GateError(f"{len(bad)} named test(s) not green on the unmutated tree")
    print(f"baseline: {len(names)} named tests green on the unmutated tree")


def run_table(muts):
    ids = [m["id"] for m in muts]
    if len(set(ids)) != len(ids):
        raise GateError("duplicate mutant id")
    t0 = time.monotonic()
    baseline(muts)
    failures = []
    for mut in muts:
        t = time.monotonic()
        try:
            red, lines = probe(mut)
        except GateError as e:
            red, lines = False, [f"  ANCHOR {e}"]
        verdict = "RED " if red else "FAIL"
        print(f"{verdict} {mut['id']:<4} {mut['origin']} {mut['what']}  ({time.monotonic() - t:.0f}s)")
        for line in lines:
            print(line)
        sys.stdout.flush()
        if not red:
            failures.append(mut["id"])
    print(f"{len(muts) - len(failures)}/{len(muts)} mutants red in {time.monotonic() - t0:.0f}s")
    return failures


def self_test():
    """The gate is not vacuous: an inert mutant is NOT red, a known guard mutant IS red, a
    missing and a duplicated anchor are refused, and every source is restored byte-exact."""
    by_id = {m["id"]: m for m in MUTANTS}
    known = by_id["W3"]
    inert = M("INERT", "self-test", "a no-op edit (comment text only)", known["file"],
              [("// another member over this exact batch (never this node's own), and signed\n",
                "// another member over this exact batch (never this node's own),  and signed\n")],
              dict(known["tests"]))
    missing = M("MISSING", "self-test", "an anchor that is not in the file", known["file"],
                [("this text is not in the file 4b1d", "x")], dict(known["tests"]))
    dup = M("DUP", "self-test", "an anchor that is not unique", known["file"],
            [("    }\n", "    } \n")], dict(known["tests"]))
    before = {p: (ORCH / p).read_bytes() for p in {known["file"]}}
    ok = True

    baseline([known])
    red, lines = probe(inert)
    print(f"self-test inert mutant -> {'RED' if red else 'not red'}")
    for line in lines:
        print(line)
    ok &= not red
    red, lines = probe(known)
    print(f"self-test known mutant {known['id']} -> {'RED' if red else 'not red'}")
    for line in lines:
        print(line)
    ok &= red
    for bad in (missing, dup):
        try:
            probe(bad)
            print(f"self-test {bad['id']} anchor -> accepted (WRONG)")
            ok = False
        except GateError as e:
            print(f"self-test {bad['id']} anchor -> refused: {e}")
    for p, b in before.items():
        if (ORCH / p).read_bytes() != b:
            print(f"self-test: {p} not restored byte-exact")
            ok = False
    return ok


def main(argv):
    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)
    if "--list" in argv:
        for m in MUTANTS:
            print(f"{m['id']:<4} {m['origin']} {m['file']:<26} {m['what']}")
            for n, w in m["tests"].items():
                print(f"       {n}  [{w}]")
        print(f"{len(MUTANTS)} mutants")
        return 0
    start = git_state()
    dirty_src = [line for line in start.splitlines() if line[3:].startswith("src/")]
    if dirty_src:
        print("ci_mutation_probes: src/ has local changes; refusing to mutate a dirty tree:\n"
              + "\n".join(dirty_src))
        return 2
    rc = 0
    try:
        if "--self-test" in argv:
            ok = self_test()
            print("self-test " + ("OK" if ok else "FAILED"))
            rc = 0 if ok else 1
        else:
            muts = MUTANTS
            if "--only" in argv:
                want = set(argv[argv.index("--only") + 1:])
                muts = [m for m in MUTANTS if m["id"] in want]
                if len(muts) != len(want):
                    print(f"unknown id(s): {sorted(want - {m['id'] for m in muts})}")
                    return 2
            if "--shard" in argv:
                k, n = (int(x) for x in argv[argv.index("--shard") + 1].split("/"))
                if not 1 <= k <= n:
                    print(f"bad shard {k}/{n}")
                    return 2
                muts = [m for i, m in enumerate(muts) if i % n == k - 1]
                print(f"shard {k}/{n}: {' '.join(m['id'] for m in muts)}")
            failures = run_table(muts)
            if failures:
                print("NOT RED: " + " ".join(failures))
                rc = 1
    except GateError as e:
        print(f"ci_mutation_probes: {e}")
        rc = 1
    finally:
        _restore_all()
    end = git_state()
    if end != start:
        print("ci_mutation_probes: the tree differs from the start:\n" + end)
        rc = 1
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
