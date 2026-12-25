#!/usr/bin/env bash
# Regenerate specs/traces/transaction/*.itf.json deterministically.
# Every scenario gets its own trace through `quint test --out-itf`,
# plus random `quint run` traces of 20 steps each.  The `#meta`
# block (which carries a timestamp) is stripped and each state is
# written on its own line so a trace diff reads as a chronology.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

Q=(mise exec npm:@informalsystems/quint@0.35.0 java@temurin-jre-21.0.13.1 -- quint)
SPEC=specs/transaction.qnt
OUT=specs/traces/transaction
SEEDS=(0x1 0x2 0x3 0x4)

compact() {
  python3 -I -c '
import json, sys
d = json.load(sys.stdin); d.pop("#meta", None); states = d.pop("states", [])
sys.stdout.write("{\n")
for k, v in d.items(): sys.stdout.write("  %s: %s,\n" % (json.dumps(k), json.dumps(v)))
sys.stdout.write("  \"states\": [\n")
for i, st in enumerate(states):
  sys.stdout.write("    " + json.dumps(st, sort_keys=True) + ("," if i+1 < len(states) else "") + "\n")
sys.stdout.write("  ]\n}\n")'
}

rm -rf "${OUT}"; mkdir -p "${OUT}"
tmp=$(mktemp -d); trap 'rm -rf "${tmp}"' EXIT

echo "==> scenario traces"
"${Q[@]}" test --main=transaction_ok --seed="${SEEDS[0]}" \
       --out-itf="${tmp}/{test}_{seq}.itf.json" "${SPEC}" >/dev/null
for f in "${tmp}"/*::*_*.itf.json; do
  name=$(basename "${f}" .itf.json); stripped=${name##*::}; scen=${stripped%_*}
  compact < "${f}" > "${OUT}/${scen}.itf.json"
done

echo "==> random traces"
for seed in "${SEEDS[@]}"; do
  "${Q[@]}" run --main=transaction_ok --invariant=inv --max-samples=1 \
         --max-steps=20 --seed="${seed}" --out-itf="${tmp}/r.itf.json" \
         "${SPEC}" >/dev/null
  compact < "${tmp}/r.itf.json" > "${OUT}/random_${seed}.itf.json"
done
ls "${OUT}"
