#!/usr/bin/env bash
# Regenerate specs/traces/ deterministically.
# Every scenario gets its own trace through `quint test --out-itf`,
# plus random `quint run` traces of 20 steps each.  The `#meta`
# block (which carries a timestamp) is stripped and each state is
# written on its own line so a trace diff reads as a chronology.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

Q=(mise exec npm:@informalsystems/quint@0.35.0 java@temurin-jre-21.0.13.1 -- quint)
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

rm -rf specs/traces
tmp=$(mktemp -d); trap 'rm -rf "${tmp}"' EXIT

for model in budget transaction; do
  spec=specs/${model}.qnt
  out=specs/traces/${model}
  mkdir -p "${out}" "${tmp}/${model}"

  echo "==> scenario traces of ${model}"
  "${Q[@]}" test --main="${model}_ok" --seed="${SEEDS[0]}" \
         --out-itf="${tmp}/${model}/{test}_{seq}.itf.json" "${spec}" >/dev/null
  for f in "${tmp}/${model}"/*::*_*.itf.json; do
    name=$(basename "${f}" .itf.json); stripped=${name##*::}; scen=${stripped%_*}
    compact < "${f}" > "${out}/${scen}.itf.json"
  done

  echo "==> random traces of ${model}"
  for seed in "${SEEDS[@]}"; do
    "${Q[@]}" run --main="${model}_ok" --invariant=inv --max-samples=1 \
           --max-steps=20 --seed="${seed}" --out-itf="${tmp}/r.itf.json" \
           "${spec}" >/dev/null
    compact < "${tmp}/r.itf.json" > "${out}/random_${seed}.itf.json"
  done
  ls "${out}"
done
