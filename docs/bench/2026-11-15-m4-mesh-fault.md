# Fault decision (M4, #452)

Criterion micro-benchmark `mesh_route` of `mimic-core`, group `mesh_fault` ([SPEC FLT-10](../SPEC.md#1228-m4--fault-injection-452)):
one `mesh::fault::Faults::decide` over 16 faults of 16 header items each (and a method and a path
prefix) where none holds, and over `faults: []`. Budget: at most 2 µs and at most 50 ns.

```
cargo bench -p mimic-core --bench mesh_route -- mesh_fault --warm-up-time 1 --measurement-time 3
```

"None holding" is measured in its worst case (PM decision of 2026-11-18 on #452): every fault
holds its first 15 items and fails on the last one, so all 256 items are evaluated. The request
has 20 lines: 4 common ones and `X-H0` to `X-H15`, with the names in upper case so that each
name lookup folds the case.

Since #802 the group also measures, with no budget, one fault of 112 header items whose names
are each on 2 of the request's 224 lines.

## 2026-12-17 (#802, chain of the lines of a name)

| Date | Machine | Load during the run | Result |
|---|---|---|---|
| 2026-12-17 | Intel i7-8750H @ 2.20 GHz, 12 threads, rustc 1.99.1, release profile | not controlled: load average 1.6 to 2.2 (other agents may run) | see below |

`main` is b459eefe (#801). The runs alternate: `main` (`--save-baseline mainA`), the PR
(`--baseline mainA`), `main` again (`mainB`), the PR again (`--baseline mainB`). Default
criterion times. The last case is new in this PR; its `main` time is from one run of the
same bench source over the `main` matcher.

| Case | `main` (95 % interval, 2 runs) | #802 (95 % interval, 2 runs) | Budget |
|---|---|---|---|
| 16 faults x 16 header items, 15 items of each fault hold and the last fails (worst case) | 1.10 to 1.13 µs | 1.18 to 1.27 µs (+8 % to +14 %) | 2 µs |
| `faults: []` | 6.6 to 6.8 ns | 6.6 to 6.6 ns | 50 ns |
| 16 faults x 16 header items, the request has none of the headers (the first item of each fault fails) | 228 to 238 ns | 248 to 261 ns (+9 % to +11 %) | none |
| 16 faults x 16 header items, no item shared by two faults, so the request carries 244 lines | 9.6 to 9.9 µs | 9.8 to 10.7 µs (+2 % to +4 %) | none |
| 1 fault of 112 header items equal to `a,b`, each name on 2 of the 224 lines (`a`, then `b`) | 179 to 181 µs | 7.7 to 7.8 µs (-95.7 %) | none |

`Matches::lines` now links each line of an item name to the next line of the same name, and an
item joins only the lines of this chain. Before, an item whose name was on more than one line
compared its name with every later line of the request, so 112 items x 224 lines cost about
170 000 counter units (FLT-10 counter case 2); now they cost under 5 600.

The worst case moves by more than 10 % in one of the two pairs, and stays under its budget. A
variant that makes the chain only when a name repeats (no allocation for most requests) and a
variant that keeps the old shortcut for a name on one line did not measure faster (+17 % and
+21 % against `mainB` and `main`), so the cost is not the allocation; the simpler code stays.

## 2026-12-17 (#800, random-key hash map, superseded)

| Date | Machine | Load during the run | Result |
|---|---|---|---|
| 2026-12-17 | Intel i7-8750H @ 2.20 GHz, 12 threads, rustc 1.99.1, release profile | not controlled: other builds of other agents may run | see below |

`main` is 2fd789f7 (the `name_key` table), with `--save-baseline main`; the PR is the
random-key hash map of #800, with `--baseline main`. Default criterion times.

| Case | `main` (95 % interval) | #800 (95 % interval) | Budget |
|---|---|---|---|
| 16 faults x 16 header items, 15 items of each fault hold and the last fails (worst case) | 833 to 845 ns | 1.19 to 1.22 µs | 2 µs |
| `faults: []` | 6.6 to 6.7 ns | 6.6 to 6.8 ns | 50 ns |
| 16 faults x 16 header items, the request has none of the headers (the first item of each fault fails) | 261 to 266 ns | 265 to 271 ns | none |
| 16 faults x 16 header items, no item shared by two faults, so the request carries 244 lines | 6.13 to 6.23 µs | 9.94 to 10.2 µs | none |

The header names of the items are in a hash map with a random hash key (SipHash-1-3), so a
policy author cannot choose names whose lookups collide. A request line whose name has the
length of an item name (the lengths of 63 bytes and more count as one) is hashed once; a line
of another length is not. A name with an upper-case letter is first copied in lower case. The
last case costs about 40 ns a line. A scratch case that is not committed (256 names of 256
bytes with the same length and the same first and last 8 bytes, and 227 lines of the same
shape) took 1.92 ms with the `name_key` table and 48 µs with the hash map.

The bench overstates the cost of production requests: its `X-H0` to `X-H15` names are in upper
case, so each of these lines is copied. In production, the names come from
`http::HeaderName::as_str()`, which is always lower case, so no line is copied.

## 2026-11-18 (superseded)

| Date | Machine | Load during the run | Result |
|---|---|---|---|
| 2026-11-18 | Intel i7-8750H @ 2.20 GHz, 12 threads, rustc 1.99.1, release profile | not controlled: load average 2 to 5.7 (other builds of other agents may run) | see below |

| Case | time (95 % interval) | Budget |
|---|---|---|
| 16 faults x 16 header items, 15 items of each fault hold and the last fails (worst case) | 761 to 818 ns | 2 µs |
| `faults: []` | 7.6 to 7.9 ns | 50 ns |
| 16 faults x 16 header items, the request has none of the headers (the first item of each fault fails) | 338 to 441 ns | none |
| 16 faults x 16 header items, no item shared by two faults, so the request carries 244 lines | 7.2 to 7.3 µs | none |

`Faults::new` prepares the faults once, when the view is built: the repeated names of a match
are dropped (only the first item of a name counts), each header name is held once, and each
`(name, value)` item once. A request then looks each of its lines up once in a table of those
names, and compares each item once, however many faults hold it. The worst case costs 20
lookups and 31 item comparisons, not 256 scans of the request's lines.

The last case has no budget: the 240 lines it needs for 15 items of every fault to hold are
each looked up once (about 25 ns a line, with the case folded), and that cost is the request's
size, not the number of faults.

## 2026-11-15 (superseded)

The first run measured "none holding" with the request carrying none of the headers, the cheap
case: 345 to 355 ns, `faults: []` 8.7 to 8.8 ns, and the worst case 14.4 to 14.6 µs, over the
budget. Each item then scanned the request's fields for its name (15 x 15 name comparisons per
fault).
