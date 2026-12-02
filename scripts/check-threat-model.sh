#!/usr/bin/env bash
# #613, spec §12.32 (THM-03): every row of the threat table and of the data inventory of
# docs/security/THREAT_MODEL.md refers to a criterion of docs/SPEC.md or to an item of §11.1.
#
#     scripts/check-threat-model.sh [THREAT_MODEL.md SPEC.md]
#
# A reference to a criterion is its ID (`CTL-11`). A reference to an accepted limit is
# `§11.1 "<text>"`, where <text> is part of one §11.1 item (whitespace is normalised). A row is
# invalid when: its cell count differs from its header, or a cell is empty; its ID is not unique;
# its References cell names nothing; it names an ID that has no criteria row in the spec; it names
# a §11.1 text that §11.1 does not hold; in the threat table, its Residual risk is not `none` and
# it names no §11.1 item. Every line between the markers is a table line (no blank line, no indent),
# and the line after the header is a `|---|` separator. Exit 0 when all holds, else exit 1 with one line per cause.
# POSIX awk only (the runner's awk is mawk): no interval expressions, no gawk extensions.
# Self-test: scripts/test_check_threat_model.sh.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
model=${1:-$root/docs/security/THREAT_MODEL.md}
spec=${2:-$root/docs/SPEC.md}

for f in "$model" "$spec"; do
  [[ -r $f ]] || { echo "check-threat-model: $f: cannot read" >&2; exit 1; }
done

LC_ALL=C awk -v model="$model" -v spec="$spec" '
function trim(s) { sub(/^[ \t]+/, "", s); sub(/[ \t]+$/, "", s); return s }
function squeeze(s) { gsub(/[ \t]+/, " ", s); return trim(s) }
function err(msg) { print "check-threat-model: " model ": " msg; bad = 1 }

# Splits a table line "| a | b |" into cells[1..n]; returns n.
function split_row(line,    n, i, parts, k) {
  line = trim(line)
  sub(/^\|/, "", line)
  sub(/\|$/, "", line)
  k = split(line, parts, "|")
  for (i = 1; i <= k; i++) cells[i] = trim(parts[i])
  return k
}

function check_row(table, line,    n, i, id, refs, phrase, rest, nrefs, nlimits, token, res) {
  n = split_row(line)
  id = cells[1]
  if (id == "") id = "(row " rows[table] + 1 ")"
  rows[table]++
  if (n != ncols[table]) { err(table " " id ": " n " cells, the header has " ncols[table]); return }
  for (i = 1; i <= n; i++) if (cells[i] == "") { err(table " " id ": the cell \"" header[table, i] "\" is empty"); return }
  if ((table, id) in seen) err(table " " id ": the ID is not unique")
  seen[table, id] = 1

  refs = cells[refcol[table]]
  nrefs = 0
  nlimits = 0
  # §11.1 items first, then remove them so that their text is not read as IDs.
  rest = refs
  while (match(rest, /§11\.1 "[^"]*"/)) {
    phrase = substr(rest, RSTART, RLENGTH)
    rest = substr(rest, 1, RSTART - 1) " " substr(rest, RSTART + RLENGTH)
    sub(/^[^"]*"/, "", phrase)
    sub(/"$/, "", phrase)
    phrase = squeeze(phrase)
    nrefs++
    nlimits++
    if (phrase == "" || index(limits, phrase) == 0) err(table " " id ": no item of §11.1 holds \"" phrase "\"")
  }
  while (match(rest, /[A-Z][A-Z]+-[0-9][0-9]+/)) {
    token = substr(rest, RSTART, RLENGTH)
    rest = substr(rest, RSTART + RLENGTH)
    nrefs++
    if (!(token in criteria)) err(table " " id ": the criterion " token " is not in " spec)
  }
  if (nrefs == 0) err(table " " id ": the References cell names no criterion and no §11.1 item")
  res = tolower(cells[rescol]); sub(/\.$/, "", res)
  if (table == "threats" && res != "none" && nlimits == 0)
    err(table " " id ": the residual risk is not none, and the row names no §11.1 item")
}

# Pass 1: the spec. Criteria rows of every table, and the text of §11.1.
FILENAME == spec {
  if ($0 ~ /^\| [A-Z][A-Z]+-[0-9][0-9]+ \|/) { t = $0; sub(/^\| /, "", t); sub(/ .*/, "", t); criteria[t] = 1 }
  if ($0 ~ /^### 11\.1 /) { in_limits = 1; seen_limits = 1; next }
  if (in_limits && $0 ~ /^##/) in_limits = 0
  if (in_limits) limits = limits " " $0
  next
}

# Pass 2: the threat model.
FNR == 1 { limits = squeeze(limits) }
/^<!-- thm-(threats|data):begin -->$/ {
  t = $0; sub(/^<!-- thm-/, "", t); sub(/:begin -->$/, "", t)
  if (t in begun) err("the marker " $0 " is not unique")
  begun[t] = 1; table = t; state = "header"; next
}
/^<!-- thm-(threats|data):end -->$/ {
  t = $0; sub(/^<!-- thm-/, "", t); sub(/:end -->$/, "", t)
  if (table != t) err("the marker " $0 " has no begin marker before it")
  ended[t] = 1; table = ""; next
}
# Between the markers every line is a table line: GFM ends a table at a blank line, and renders as rows
# lines that this check would otherwise skip (no leading pipe, an indent).
table != "" {
  if ($0 !~ /^\|.*\|$/) {
    err(table " line " FNR ": not a table line (a table line starts and ends with |, with no indent, and is not blank)")
    next
  }
  if (state == "header") {
    ncols[table] = split_row($0)
    for (i = 1; i <= ncols[table]; i++) {
      header[table, i] = cells[i]
      if (cells[i] == "References") refcol[table] = i
      if (table == "threats" && cells[i] == "Residual risk") rescol = i
    }
    if (!refcol[table]) err(table ": the header has no References column")
    if (table == "threats" && !rescol) err(table ": the header has no Residual risk column")
    state = "separator"; next
  }
  if (state == "separator") {
    state = "rows"
    if ($0 ~ /^\|( *:?-+:? *\|)+$/ && split_row($0) == ncols[table]) next
    # Not a separator: GFM renders no table. Report it, and check the line as a row.
    err(table " line " FNR ": the line after the header is not a separator of " ncols[table] " cells (|---|)")
  }
  if (refcol[table]) check_row(table, $0)
  next
}

END {
  if (!seen_limits) { print "check-threat-model: " spec ": no section 11.1"; bad = 1 }
  n = split("threats data", names, " ")
  for (i = 1; i <= n; i++) {
    t = names[i]
    if (!(t in begun)) err("the marker <!-- thm-" t ":begin --> is missing")
    else if (!(t in ended)) err("the marker <!-- thm-" t ":end --> is missing")
    else if (!rows[t]) err(t ": the table has no row")
  }
  exit bad
}
' "$spec" "$model"
