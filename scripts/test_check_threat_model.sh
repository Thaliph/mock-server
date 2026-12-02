#!/usr/bin/env bash
# #613, spec §12.NN (THM-03): tests of scripts/check-threat-model.sh on fixture files. Each case writes a
# small threat model and a small spec, runs the check on them, and compares the exit code and the cause.
# Run from anywhere: bash scripts/test_check_threat_model.sh
set -euo pipefail

check="$(cd "$(dirname "$0")" && pwd)/check-threat-model.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail=0

# A spec with two criteria and one §11.1 item that spans two lines.
spec="$tmp/SPEC.md"
cat > "$spec" <<'EOF'
## 11. Security baseline

### 11.1 Accepted limits

- **A namespace user can push reports** into another deployment of the
  same namespace.

## 12. Delivery plan

| ID | Criterion |
|---|---|
| ABC-01 | First. |
| ABC-02 | Second. |
EOF

header_threats='| ID | Attacker | Residual risk | References |
|---|---|---|---|'
header_data='| ID | Place | References |
|---|---|---|'
good_threat='| T-01 | A user. | none | ABC-01 |'
limited_threat='| T-02 | A user. | Pushes. | ABC-02; §11.1 "another deployment of the same namespace" |'
good_data='| D-01 | Memory. | ABC-01, ABC-02 |'

# model <threat rows> <data rows>: a model with both tables and their markers.
model() {
  printf '# Model\n\n<!-- thm-threats:begin -->\n%s\n%s\n<!-- thm-threats:end -->\n\n<!-- thm-data:begin -->\n%s\n%s\n<!-- thm-data:end -->\n' \
    "$header_threats" "$1" "$header_data" "$2"
}

# case_run <name> <want exit: 0|1> <want text in the output, or ""> <model content>
case_run() {
  local name=$1 want=$2 text=$3 content=$4 rc=0
  printf '%s\n' "$content" > "$tmp/$name.md"
  "$check" "$tmp/$name.md" "$spec" > "$tmp/$name.out" 2>&1 || rc=$?
  if [[ $rc -ne $want ]]; then
    echo "FAIL $name: exit $rc, want $want"
    sed 's/^/    /' "$tmp/$name.out"
    fail=1
  elif [[ -n $text ]] && ! grep -qF -- "$text" "$tmp/$name.out"; then
    echo "FAIL $name: the output does not hold: $text"
    sed 's/^/    /' "$tmp/$name.out"
    fail=1
  else
    echo "ok   $name"
  fi
}

case_run thm_03_valid_pair_passes 0 "" \
  "$(model "$good_threat
$limited_threat" "$good_data")"

case_run thm_03_limit_text_across_a_line_break_passes 0 "" \
  "$(model "$limited_threat" "$good_data")"

case_run thm_03_row_without_reference_fails 1 "T-01: the References cell names no criterion and no §11.1 item" \
  "$(model '| T-01 | A user. | none | see the spec |' "$good_data")"

case_run thm_03_unknown_criterion_fails 1 "D-01: the criterion ABC-03 is not in" \
  "$(model "$good_threat" '| D-01 | Memory. | ABC-01, ABC-03 |')"

case_run thm_03_unknown_limit_text_fails 1 'T-02: no item of §11.1 holds "another namespace"' \
  "$(model '| T-02 | A user. | Pushes. | ABC-02; §11.1 "another namespace" |' "$good_data")"

case_run thm_03_residual_risk_without_limit_fails 1 "T-02: the residual risk is not none, and the row names no §11.1 item" \
  "$(model '| T-02 | A user. | Pushes. | ABC-02 |' "$good_data")"

case_run thm_03_data_row_may_name_only_a_limit 0 "" \
  "$(model "$good_threat" '| D-01 | Backup. | §11.1 "A namespace user can push reports" |')"

case_run thm_03_wrong_cell_count_fails 1 "D-01: 2 cells, the header has 3" \
  "$(model "$good_threat" '| D-01 | ABC-01 |')"

case_run thm_03_empty_cell_fails 1 'T-01: the cell "Attacker" is empty' \
  "$(model '| T-01 |  | none | ABC-01 |' "$good_data")"

case_run thm_03_duplicate_id_fails 1 "D-01: the ID is not unique" \
  "$(model "$good_threat" "$good_data
$good_data")"

case_run thm_03_missing_marker_fails 1 "the marker <!-- thm-data:begin --> is missing" \
  "$(printf '<!-- thm-threats:begin -->\n%s\n%s\n<!-- thm-threats:end -->\n' "$header_threats" "$good_threat")"

case_run thm_03_missing_end_marker_fails 1 "the marker <!-- thm-data:end --> is missing" \
  "$(model "$good_threat" "$good_data" | sed '/thm-data:end/d')"

case_run thm_03_empty_table_fails 1 "threats: the table has no row" \
  "$(printf '<!-- thm-threats:begin -->\n%s\n<!-- thm-threats:end -->\n<!-- thm-data:begin -->\n%s\n%s\n<!-- thm-data:end -->\n' "$header_threats" "$header_data" "$good_data")"

case_run thm_03_missing_separator_fails 1 "threats line 5: the line after the header is not a separator of 4 cells" \
  "$(model '| T-01 | A user. | none | XYZ-99 |' "$good_data" | sed '/^|---|---|---|---|$/d')"
if ! grep -qF "T-01: the criterion XYZ-99 is not in" "$tmp/thm_03_missing_separator_fails.out"; then
  echo "FAIL thm_03_missing_separator_fails: the row after the header is not checked"
  fail=1
fi

case_run thm_03_separator_with_wrong_cell_count_fails 1 "the line after the header is not a separator of 3 cells" \
  "$(model "$good_threat" "$good_data" | sed 's/^|---|---|---|$/|---|---|/')"

case_run thm_03_row_without_leading_pipe_fails 1 "threats line 7: not a table line" \
  "$(model "$good_threat
T-02 | A user. | Pushes. | QQQ-01 | extra |" "$good_data")"

case_run thm_03_indented_row_fails 1 "data line 12: not a table line" \
  "$(model "$good_threat" "  | D-02 | Memory. |  |
$good_data")"

case_run thm_03_blank_line_in_a_table_fails 1 "threats line 7: not a table line" \
  "$(model "$good_threat

$limited_threat" "$good_data")"

case_run thm_03_every_cause_is_reported 1 "D-01: the criterion ABC-09 is not in" \
  "$(model '| T-01 | A user. | none | none |' '| D-01 | Memory. | ABC-09 |')"
if ! grep -qF "T-01: the References cell names no criterion" "$tmp/thm_03_every_cause_is_reported.out"; then
  echo "FAIL thm_03_every_cause_is_reported: the first cause is missing"
  fail=1
fi

exit "$fail"
