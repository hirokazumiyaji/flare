#!/usr/bin/env bash
# Typecheck and model-check the specs under specs/.  A row passes
# only when quint's exit code and output agree: exit 0 and no
# [violation] for ok rows, non-zero exit with [violation] for
# mutant rows.  Parse errors, bad module names and a missing quint
# all read as non-zero with no [violation], so both row kinds fail
# on them.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

Q=(mise exec npm:@informalsystems/quint@0.35.0 java@temurin-jre-21.0.13.1 -- quint)

# On the default port, quint would use the server of another check on this
# machine, and fail as soon as that one ends.
endpoint=localhost:$((20000 + $$ % 10000))
samples=10000
run_steps=10
run_seed=0x1

# row: <mode> <how> <main> <invariant>.  verify:N covers all histories
# of N steps; Apalache does not finish one step more within 8 minutes.
checks=(
  "ok      verify:3 transaction_ok                                     inv"
  "ok      run    transaction_ok                                       inv"
  "violate run    transaction_mut_staged_applied_at_once               I_visible"
  "violate run    transaction_mut_partial_batch                        I_visible"
  "violate run    transaction_mut_stamp_per_write                      I_visible"
  "violate run    transaction_mut_empty_commit_reverts                 I_visible"
  "violate run    transaction_mut_failed_rollback_closes_server        I_open_is_known"
  "violate run    transaction_mut_refused_commit_skips_rollback        I_rollback_attempted"
  "violate run    transaction_mut_get_after_write                      I_no_get_after_write"
  "violate run    transaction_mut_read_live_store                      I_snapshot_reads"
  "violate run    transaction_mut_unknown_retries                      I_applied_once"
  "ok      verify:5 budget_ok                                          inv"
  "ok      run    budget_ok                                            inv"
  "violate run    budget_mut_excludes_references                       I_ledger"
  "violate run    budget_mut_excludes_metadata                         I_ledger"
  "violate run    budget_mut_excludes_users                            I_ledger"
  "violate run    budget_mut_excludes_staged                           I_ledger"
  "violate run    budget_mut_compare_just_new_item                     I_within_limit"
  "violate run    budget_mut_shrink_also_refused                       I_only_growth_is_refused"
  "violate run    budget_mut_abort_keeps_bytes                         I_ledger"
  "violate run    budget_mut_rescue_keeps_bytes                        I_ledger"
  "violate run    budget_mut_refused_commit_keeps_fitted               I_refusal_changes_nothing"
  "violate run    budget_mut_release_staged_twice                      I_no_underflow"
  "ok      verify:5 bindings_ok                                        inv"
  "ok      run    bindings_ok                                          inv"
  "violate run    bindings_mut_excludes_references                     I_live"
  "violate run    bindings_mut_leave_releases_one_scope                I_live"
  "violate run    bindings_mut_rebind_keeps_previous                   I_live"
  "violate run    bindings_mut_refused_nodes_keep_bytes                I_live"
  "violate run    bindings_mut_refused_value_stays_bound               I_refusal_changes_nothing"
  "violate run    bindings_mut_compare_just_new_value                  I_within_limits"
  "violate run    bindings_mut_shrink_also_refused                     I_only_growth_is_refused"
)

t0=$(date +%s)
for spec in specs/*.qnt; do
  echo "==> typecheck ${spec}"
  "${Q[@]}" typecheck "${spec}"
  echo "==> tests ${spec}"
  "${Q[@]}" test --main="$(basename "${spec}" .qnt)_ok" "${spec}"
done

echo "==> checks (run with ${samples} samples, seed ${run_seed})"
for row in "${checks[@]}"; do
  read -r mode how main inv <<<"${row}"
  spec=specs/${main%%_*}.qnt
  r0=$(date +%s); set +e
  if [[ ${how} == verify:* ]]; then
    out=$("${Q[@]}" verify --main="${main}" --invariant="${inv}" \
               --max-steps="${how#*:}" --server-endpoint="${endpoint}" \
               "${spec}" 2>&1); code=$?
  else
    out=$("${Q[@]}" run --main="${main}" --invariant="${inv}" \
               --max-samples="${samples}" --max-steps="${run_steps}" \
               --seed="${run_seed}" "${spec}" 2>&1); code=$?
  fi
  set -e; dt=$(( $(date +%s) - r0 ))
  violated=no; grep -q '\[violation\]' <<<"${out}" && violated=yes
  if [[ ${mode} == ok ]]; then
    [[ ${code} -eq 0 && ${violated} == no ]] && pass=ok || pass=FAIL
  else
    [[ ${code} -ne 0 && ${violated} == yes ]] && pass=ok || pass=FAIL
  fi
  printf '%-4s %-45s %-25s  (%ss)\n' "${pass}" "${main}" "${inv}" "${dt}"
  if [[ ${pass} == FAIL ]]; then
    echo "  exit=${code} violated=${violated}"
    echo "${out}" | tail -20 | sed 's/^/  /'; exit 1
  fi
done

echo "==> done in $(( $(date +%s) - t0 ))s"
