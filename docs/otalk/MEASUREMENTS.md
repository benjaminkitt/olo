# Measuring otalk on Olo

The [r8 editor runs](#eighth-pilot-build) missed the proposed 100 ms
target. Reusing Billing’s compiler check saved work when the Hours
interface stayed the same. The time to see an edit varied with the run.

## Eighth pilot build

Both release builds timed the watcher while another action typed in
Hours. In the first build, changing the body of a grouping function
also recompiled Billing. The second build reused Billing’s successful
check when all compiler inputs matched. We ran two rounds of 25 new
edits per build and window count, reversing build order in round two.
Each pair below gives the median and nearest-rank p95 in milliseconds.
The first layer is separate from subsequent saves.

| Run | Windows | Saves | First to show the edit | Last to show it |
| --- | ---: | ---: | ---: | ---: |
| Before | 1 | 50 | 125.9 / 152.5 | 125.9 / 152.5 |
| r8 | 1 | 50 | 92.3 / 108.8 | 92.3 / 108.8 |
| Before | 2 | 50 | 107.0 / 136.6 | 116.8 / 144.8 |
| r8 | 2 | 50 | 104.0 / 144.5 | 113.6 / 153.5 |
| r8 repeat | 1 | 50 | 142.5 / 169.6 | 142.5 / 169.6 |
| r8 repeat | 2 | 50 | 97.8 / 152.8 | 108.7 / 161.7 |

In the paired one-window run, time from readiness to publication
fell from 25.5 / 35.1 to 12.1 / 15.3 ms. Compilation took 4.2 / 5.5,
checks 28.9 / 35.1 and layout and paint 1.7 / 3.5 ms on r8. The
one-window repeat was slower than either paired run. Other builds
shared the computer. These results give no consistent speedup.

We also started 25 new profiles per window count with `--watch --typing
--profiles 25 --edits 1 --idle 1`. One run stopped after 12 complete
profiles. We collected the other 13 in a second run. Each completed
profile contributed a first layer and one further edit.

| Windows | Startup | First layer, first window | Next edit, first window | Next edit, last window |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 435.0 / 488.3 | 142.6 / 178.7 | 117.4 / 157.8 | 117.4 / 157.8 |
| 2 | 416.7 / 508.5 | 143.5 / 179.9 | 109.3 / 156.6 | 134.4 / 173.3 |

Every counted edit overlapped typing and reached all expected windows.
The monitored processes accumulated zero CPU ticks and zero context
switches during the one-second idle samples.

## Live edits on December 26, 2026

Hours kept the note and displayed all 150 timed edits in the first two
builds. The [packaged pilot](#pilot-binary) reached a 95th percentile
of 177 ms for a new behavior in one window. **The 100 ms target is
still open.** In the second build, the 95th percentile for a
new behavior was 420 ms in one window and 472 ms until both windows had
shown it. Median check time fell from 180 ms to 46 ms in the one-window
run. Publication and building the replacement window took most of the
remaining time.

These runs used an Intel Core Ultra 7 356H with 16 logical processors,
Linux 7.3.4-300.fc45.x86_64 and a 2560 × 1600 Olo test desktop at 2×
and 120 Hz. Olo used llvmpipe (LLVM 23.1.5, 256 bits). The computer
was also running builds. Treat small differences between runs with care.
The figures below measure Olo code on this machine. The earlier Ply3
figures in the proposal describe a different program.

Both executables came from the release profile. The first host had
SHA-256 `ccfe323d797953867b2c70ca517e5b18ea6fba21898334ef0c62f11382ee7cc9`.
The second had SHA-256
`4332cf2675343b9364901c7cc669de18e48b139551b08061a2305e96607ad405`.
The second host ran up to four checks at once. Each case started with
a fresh VM and records. A worker could use the same compiled program
again after a passing check. A second window could reuse an exact data
binding. Further changes to startup recovery, draft persistence and
Notebook indexing came after these builds.

[otalk-cost](../../tools/dev/otalk-cost) starts a fresh Atlas profile
with four entries for each run. It types in Note during each change,
verifies the resulting text and waits for the compositor to report the
new revision. The timer starts before launching the local edit command.
It includes process startup, checks, durable writes, the window vote,
layout, paint and presentation. The first layer uses a new profile. Each
of the next 25 changes also uses a new command process. This tests a
running app and warm filesystem caches. No check result can cross
those processes. The two-window figure uses the later presentation.

The alternating series switches the group order. The new edits also
add a different duration threshold and display how many entries
exceed it. Times are milliseconds. Percentiles use nearest rank.
Startup and first layer are single observations. RSS totals cover the
app process and its descendants in MiB, including any shared pages
counted in more than one process.

| Build | Series | Windows | Startup | First layer | p50 | p95 | RSS before | RSS after |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | Alternating | 1 | 537.5 | 344.4 | 382.1 | 520.5 | 202.9 | 221.7 |
| 1 | New | 1 | 427.4 | 499.0 | 492.7 | 621.6 | 197.8 | 218.4 |
| 1 | New | 2 | 418.6 | 509.5 | 555.1 | 596.0 | 216.2 | 272.9 |
| 2 | Alternating | 1 | 537.6 | 289.4 | 311.0 | 423.3 | 202.9 | 221.7 |
| 2 | New | 1 | 480.2 | 255.1 | 357.1 | 419.8 | 204.5 | 219.9 |
| 2 | New | 2 | 462.4 | 269.4 | 295.2 | 472.3 | 222.2 | 274.5 |

Each five-second idle interval recorded zero CPU ticks and zero context
switches. No presentation was missing. Every timed edit overlapped input.
An earlier two-window setup placed both surfaces in one tab group. The
script now verifies that both are visible and separate before recording.

The second build recorded the following stages on the 25 new edits in
one window. Compilation and checks are part of the time to readiness.
The values in a percentile column can come from different edits.

| Stage | p50 | p95 |
| --- | ---: | ---: |
| Request to readiness | 133.71 | 166.59 |
| Compilation | 3.78 | 5.40 |
| Checks | 46.11 | 62.05 |
| Waiting for input to settle | <0.01 | 0.02 |
| Readiness to publication | 78.67 | 95.25 |
| Publication to start of window build | 0.08 | 0.18 |
| Window build | 98.99 | 131.41 |
| End of build to vote | 3.35 | 5.37 |
| Vote to activation | 14.55 | 20.55 |
| Layout and paint | 0.88 | 1.34 |
| Submission to presentation | 15.76 | 21.53 |

## Reproduce a measurement

For routine headless checks use `/usr/bin/python3 tools/dev/otalk --build`.
For a performance probe, the lead builds the affected packages with the
release profile. In the [target discovery example](../HACKING.md#finding-the-dev-programs-for-tsession),
replace the build command with the first command below. Keep the pipe
into Python. The example exports the parent of the `release` directory
as `CARGO_TARGET_DIR` for the scripts.
Each script prints the path of its reports.

```sh
jato dev build --release --locked --message-format=json-render-diagnostics -p olo-otalk -p app_server -p olo-session -p olo-bus -p olo-fakesound
jato dev build --release --locked --message-format=json-render-diagnostics -p otalk-providers --example burst
```

Build the example only for `otalk-burst`. If the second command reports
a different target, pass its `release/examples/burst` executable to
`otalk-burst --provider PATH`. Keep the desktop target for all scripts.
Without Jato, use `cargo build` with the same arguments.

```sh
/usr/bin/python3 -IB tools/dev/otalk-cost --windows 1 --edits 25 --typing --series novel
/usr/bin/python3 -IB tools/dev/otalk-cost --windows 2 --edits 25 --typing --series novel
/usr/bin/python3 -IB tools/dev/otalk-cost --windows 1 --edits 25 --typing --series alternating
/usr/bin/python3 -IB tools/dev/otalk-cost --windows 1 --edits 25 --typing --watch
/usr/bin/python3 -IB tools/dev/otalk-cost --windows 2 --edits 25 --typing --watch
/usr/bin/python3 -IB tools/dev/otalk-cost --profiles 25 --windows 2 --edits 1 --idle 1 --typing
/usr/bin/python3 -IB tools/dev/otalk-workload atlas
/usr/bin/python3 -IB tools/dev/otalk-workload large
/usr/bin/python3 -IB tools/dev/otalk-workload notebook
/usr/bin/python3 -IB tools/dev/otalk-burst
```

For editor saves, the driver runs `watch hours --apply --timings`.
Use a host built from the same checkout. A successful change returns
`receipt` and `times`. Without `--timings`, the watcher still returns the
receipt on its own. In `samples.json`, `compile_us` includes resolving
imports and `check_us` includes the part of the save that overlapped
checks (`save_overlap_us`). The watcher reports `activation_us` for time
outside compilation and checks. The watcher's work can continue after
the first frame. Use the presentation timestamps for the visible delay.

## Agent requests

A [recorded client session](../../crates/otalk-tools/tests/mooring.jsonl)
used 37 JSON requests in 12 batches. The replay sent 7,439 bytes and
received 157,201 bytes. Five proposed changes passed their first checks.
A deliberately incomplete layer took a second attempt. No task needed
a Rust addition. The recording used an agent familiar with the API.
Batch count measures protocol exchanges. It does not establish how
many conversation turns a new author will need.

Replaying one request per release command on build 1 took 2.827 seconds
from process startup to reply and exit, summed across requests.
The individual checks for creation, the new increment, labels, the
incomplete edit, its repair, adding a kind and mapping fields took
325, 92, 103, 84, 113, 128 and 203 ms. This excludes writing requests
and waiting for the model. No end-to-end human or model time was
recorded.

## Hours and Notebook workloads

Build 1 ran each workload in a separate profile. The one-minute load averages at the three starts were 58.6, 57.4 and 46.1. The next tables report milliseconds.

| Profile | Startup | Single layer | RSS at open, MiB | RSS at end, MiB | Worker turns | Missing or failed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Hours, 4 entries | 448.238 | 483.053 | 202.8 | 238.0 | 85 | 0 |
| Hours, 40,004 entries | 605.930 | 387.697 | 285.5 | 244.1 | 84 | 0 |
| Notebook, 8,192 matches | 448.488 | 363.280 | 223.7 | 356.8 | 1511 | 0 |

Startup covers launch through first presentation. Single layer covers the checked local request through the first frame displaying the new revision. Each profile has one activation, so these numbers cannot establish the 100 ms p95 target. RSS sums the app process and descendants and can count shared memory more than once. The three traces contain no gaps.

### Native frames

The kit reports layout and painting together in the UI column. Submission is the remaining frame time. Percentiles for separate phases need not add to the total. Frames over budget took more than 8.333 ms. Each resize phase used 20 arrangements, each typing phase inserted 40 keys, and each scroll phase moved the pointer over the target and issued 144 scroll events. Native scrolling produced zero otalk worker turns.

| Profile | Activity | Frames | UI p95 | Submission p95 | Frame p50 | Frame p95 | Over budget |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Hours, 4 entries | weeks | 4 | 12.436 | 139.501 | 36.090 | 143.900 | 4 |
| Hours, 4 entries | activation | 1 | 1.118 | 18.524 | 19.642 | 19.642 | 1 |
| Hours, 4 entries | resize | 21 | 1.435 | 45.463 | 29.464 | 46.370 | 21 |
| Hours, 4 entries | typing | 41 | 0.219 | 3.007 | 1.309 | 3.156 | 2 |
| Hours, 40,004 entries | weeks | 12 | 4.509 | 23.797 | 20.475 | 26.427 | 12 |
| Hours, 40,004 entries | scroll | 259 | 0.178 | 10.400 | 6.661 | 10.543 | 57 |
| Hours, 40,004 entries | activation | 2 | 2.116 | 17.972 | 9.151 | 19.664 | 2 |
| Hours, 40,004 entries | resize | 21 | 1.888 | 46.354 | 35.542 | 47.774 | 21 |
| Hours, 40,004 entries | typing | 42 | 0.308 | 4.134 | 1.047 | 4.326 | 2 |
| Notebook, 8,192 matches | scroll | 254 | 0.420 | 8.150 | 5.935 | 8.581 | 17 |
| Notebook, 8,192 matches | search | 716 | 4.437 | 8.988 | 3.352 | 11.472 | 54 |
| Notebook, 8,192 matches | activation | 23 | 8.982 | 10.815 | 4.540 | 16.053 | 5 |
| Notebook, 8,192 matches | indexed-search | 708 | 4.665 | 8.291 | 4.555 | 10.892 | 68 |
| Notebook, 8,192 matches | cancel | 41 | 1.920 | 6.971 | 2.607 | 8.478 | 3 |
| Notebook, 8,192 matches | resize | 25 | 0.881 | 48.643 | 29.339 | 49.524 | 25 |
| Notebook, 8,192 matches | typing | 42 | 1.652 | 2.184 | 1.109 | 2.542 | 2 |

### Worker and search

Week changes include the menu action and reading the resulting tree. The four-entry case alternated between a blank week and four entries. The large case alternated between 40 and four entries. Each used 20 commands. The week change p50/p95 was 5.021/9.777 ms for the small log and 10.296/23.576 ms for the large log. That includes differences in the number of visible rows as well as the total database size.

The generated 252,931-byte Markdown file had 8,192 matching paragraphs, two headings and one final paragraph. The first search showed a result at 98.274 ms and finished at 1,363.834 ms. Nine subsequent queries finished at p50/p95 of 2,396.971/2,506.048 ms. Ten queries with section counts finished at 2,108.012/2,173.406 ms. For ten cancellations the time from requesting Stop to observing no pending work was 25.204/29.382 ms. Search observations include the app’s 80 ms debounce and the cost of reading its agent tree.

This table reports per-turn p95, not a sum over the full search. VM advance includes the indexing task and pending timers. VM render includes the sandbox round trip. The bridge copies state and publishes control descriptions. The current trace does not isolate text shaping from other kit layout and paint, or indexing from the rest of VM advance.

| Profile | Activity | Turns | VM advance | Operation | VM render | Bridge | Total |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Hours, 4 entries | weeks | 20 | 0.955 | 2.529 | 4.801 | 0.637 | 6.577 |
| Hours, 4 entries | activation | 3 | 0.538 | 0.336 | 5.401 | 0.653 | 6.090 |
| Hours, 4 entries | resize | 20 | 0.756 | 0.001 | 6.831 | 0.166 | 7.731 |
| Hours, 4 entries | typing | 40 | 0.804 | 21.631 | 5.043 | 0.171 | 24.616 |
| Hours, 40,004 entries | weeks | 20 | 0.653 | 2.678 | 19.655 | 0.133 | 20.784 |
| Hours, 40,004 entries | activation | 2 | 0.133 | 5.842 | 10.801 | 1.049 | 16.341 |
| Hours, 40,004 entries | resize | 20 | 0.572 | 0.001 | 16.329 | 0.165 | 16.532 |
| Hours, 40,004 entries | typing | 40 | 0.680 | 8.954 | 23.303 | 0.188 | 30.014 |
| Notebook, 8,192 matches | search | 670 | 13.305 | 0.001 | 28.831 | 7.166 | 47.586 |
| Notebook, 8,192 matches | activation | 24 | 7.093 | 0.002 | 17.706 | 3.331 | 27.989 |
| Notebook, 8,192 matches | indexed-search | 670 | 10.071 | 0.001 | 25.823 | 6.469 | 40.642 |
| Notebook, 8,192 matches | cancel | 39 | 1.795 | 1.385 | 11.173 | 2.484 | 15.501 |
| Notebook, 8,192 matches | resize | 20 | 0.840 | 0.001 | 11.091 | 2.379 | 13.711 |
| Notebook, 8,192 matches | typing | 40 | 0.789 | 20.298 | 10.920 | 2.242 | 32.628 |

### Rest and failures

The first four-second observations after typing found eight frames in each profile, spaced at the editor's specified 530 ms blink interval. After a 12-second wait, the separate `settled/hours` and `settled/notebook` runs each recorded zero frames, zero process-tree context switches and zero CPU ticks in four seconds. The initial Hours probes also had zero ticks and frames before focus.

The first Notebook probe timed out after typing. Its captured document contained exactly the original file followed by all 40 inserted characters. The repeated probe compared against the known input file and passed. The typing, scroll and resize results include software rendering and shared host load. Several frame p95 values exceeded budget, especially during resize.

## File bursts and enabled layers

Each case used 20 samples. Each cell with two times gives p50 / p95 in milliseconds. The layer tests used build 1.

Two native Files grants watched the same directory. One had access to
lengths and one to names. The probe alternated the first 1 or 64 files
between one and two bytes. It waited for the kernel watch, performed
Folder::sync, then rendered the byte total in an actual compiled
otalk runtime and checked the count and sum. That interval ends at
the computed view. It excludes display and the separate name-only
sync. Each delivery includes the watcher's 25 ms gathering interval.
The progress callback counts complete directory scans. Before and
after timings use the same example and input sizes.

| Files | Changes | Original sync | Original VM render | Original write through VM |
| --- | --- | --- | --- | --- |
| 128 | 1 | 0.251 / 0.381 | 0.121 / 0.135 | 25.652 / 26.393 |
| 128 | 64 | 0.433 / 0.631 | 0.107 / 0.131 | 25.854 / 26.290 |
| 2048 | 1 | 2.880 / 4.608 | 1.463 / 2.616 | 29.702 / 32.659 |
| 2048 | 64 | 3.316 / 6.758 | 1.651 / 3.480 | 30.628 / 35.244 |

There were 80 size renders for 80 bursts, no updates to name-only
subscribers, and no full scans after startup. The original update path
rebuilt every projected row even when the watcher named only one file.

The layer cases used separate Atlas profiles with four entries.
The first installed a single checked layer. The second installed
24 layers for distinct hour ranges. Only the layer covering 6 h 45
displayed its threshold. Each run checked 57 visible controls, drove
20 pairs of previous and next week commands, then moved the lower
threshold by a minute on each edit. Each checked command used a new
revision and the desktop's presented timestamp. Every displayed
number was checked against the threshold. These were automated local
edits while the window was otherwise idle.

| Layers | Week worker | Edit compile | Edit checks | Edit activation | Edit through presentation |
| --- | --- | --- | --- | --- | --- |
| 1 | 4.307 / 8.760 | 3.997 / 6.874 | 174.652 / 257.432 | 230.777 / 350.390 | 432.572 / 602.874 |
| 24 | 3.131 / 8.115 | 4.062 / 6.237 | 510.602 / 619.261 | 236.464 / 399.019 | 781.898 / 1061.602 |

All 40 source edits exceeded 100 ms. Validation work grew with the
enabled rules. The 40 commands in each case produced exactly 40
worker turns. Frames coalesced. All six frames in the one-layer
case and all seven in the 24-layer case exceeded 8.33 ms. Times
through submission were 35.256 / 156.237 and 22.840 / 98.418.
Software rendering and a small number of frames limit comparison.

The driver sampled each process and its descendants after the last
change. The desktop, test driver and unrelated processes were excluded.
Across six separate five-second idle intervals there were no CPU
ticks at 100 Hz and no observed context switches. Neither window
recorded an idle turn or frame.

### Files update and repeat under load

A second comparison ran the updated executable, then the preserved
original. The driver and example sources had identical SHA-256 values
in both runs. The full layout lint was running at idle priority on two
other private desktops. The host reported 16 logical CPUs and aggregate
one-minute load averages of 60.10 before the update run, 56.74 between
runs and 52.45 after the repeat. These consecutive trials describe
that workload. Both shared the host with other work.

| Files | Changes | Repeated original sync | Updated sync | Updated VM render | Updated write through VM |
| --- | --- | --- | --- | --- | --- |
| 128 | 1 | 0.271 / 0.286 | 0.094 / 0.119 | 0.162 / 0.197 | 25.430 / 25.865 |
| 128 | 64 | 0.419 / 0.641 | 0.456 / 1.016 | 0.113 / 0.160 | 26.019 / 27.207 |
| 2048 | 1 | 4.677 / 5.973 | 0.064 / 0.076 | 2.325 / 2.999 | 27.591 / 28.594 |
| 2048 | 64 | 3.628 / 6.173 | 0.808 / 1.375 | 2.367 / 2.648 | 28.611 / 29.304 |

In each run, 80 bursts again produced 80 size updates and renders.
There were no name-only notifications, full rescans after startup,
idle CPU ticks or observed context switches. The one-file sync no
longer rebuilt the whole list. Changing half the small folder cost a
little more. The visible total still visits every document. Inserting
and deleting rows can move adjoining rows. A held preview keeps its
old allocation, so the first later visible change may copy that vector.

The update applies the affected names in one publication, preserves
name or ID order according to the grant and checks the byte limit
before publishing. A lost watch or a changed directory requires a
fresh scan. Tests compare incremental updates with fresh scans under
full, name-only and size-only access. They cover replacements, moves,
revocation, previews, notification counts and folder recovery.

### Repeating the provider and layer cases with build 2

The same machine ran 20 samples per case. The one-minute load average
went from 31.19 to 27.26. Each pair gives p50 / p95 in milliseconds.

| Files | Changes | Sync | Render | Write through VM |
| --- | --- | --- | --- | --- |
| 128 | 1 | 0.065 / 0.210 | 0.146 / 0.167 | 25.442 / 25.836 |
| 128 | 64 | 0.708 / 0.767 | 0.136 / 0.184 | 26.195 / 26.533 |
| 2048 | 1 | 0.130 / 0.246 | 1.648 / 2.189 | 27.037 / 27.612 |
| 2048 | 64 | 0.599 / 0.947 | 1.625 / 3.777 | 27.726 / 30.089 |

| Layers | Week worker | Compile | Checks | Activation | Edit through presentation |
| --- | --- | --- | --- | --- | --- |
| 1 | 2.776 / 6.231 | 3.687 / 4.422 | 40.418 / 48.369 | 223.926 / 342.231 | 262.864 / 386.919 |
| 24 | 3.380 / 5.820 | 5.633 / 10.033 | 83.756 / 96.996 | 226.866 / 299.039 | 320.560 / 405.325 |

The 80 bursts produced 80 size updates and renders, zero name-only
notifications and zero full rescans. The six idle intervals recorded no
CPU ticks, thread starts, thread exits or context switches. Neither
window produced an idle frame or worker turn. The week changes coalesced
into three and eight frames respectively. All eleven exceeded the frame
budget and all 40 source edits exceeded 100 ms.

## Permission writes on the edit path

Five additional traced edits per host found eight permission database
syncs per change in build 2. In a release built from the same source with
the grant change, the owner transferred eligible permissions for the
app, caller and unchanged layers in one transaction. It used SQLite's
write-ahead log and full synchronization. The owner issued one permission
sync per edit. Median summed permission sync time dropped from 32.631 ms
to 4.913 ms. Both issued one records database sync per edit. The traces
ran under one-minute loads of 78.40 to 77.65 and 63.78 to 64.28.

We then ran 25 new edits with typing in one window on each host, without
tracing system calls. The grant build had SHA-256
`e2d997fd7ca72cd53da4c2ee3035eb29298c2acfd90b3654e58927f569ff95dd`.
One-minute load decreased from 64.82 to 64.23 during the first run and
to 63.65 during the second. All 50 edits reached the screen during
typing. Both five-second idle intervals recorded zero CPU time.

| Release | Startup | Request to ready | Checks | Ready to publication | Window build | Edit through presentation |
| --- | ---: | --- | --- | --- | --- | --- |
| Build 2 | 392.786 | 99.580 / 137.292 | 45.489 / 54.787 | 45.413 / 74.335 | 67.687 / 107.291 | 254.024 / 309.453 |
| Build 2 with batched grants | 511.333 | 98.119 / 136.256 | 45.794 / 52.361 | 42.009 / 52.676 | 37.024 / 46.366 | 217.663 / 262.798 |

Startup is one observation per build. Total latency still exceeds the
100 ms target. The median request already spent 98 ms reaching readiness.
Changing only the permissions database cannot bring a full edit under
that target.

## Separating Notebook scans and text layout

[otalk-notebook-trace](../../tools/dev/otalk-notebook-trace) ran with
a single public Notebook window at 120 Hz using a release host with
SHA-256 `11599a68ba9920012bde4e2d00952d7e25da2cc5eb8c2d67d0ab5c931df3bf90`.
The generated 252,931-byte document had 8,196 paragraphs and 8,192
matches. Each of the five phases had exactly 66 scan slices and 67
worker turns. Each number below is a sum in milliseconds for one
complete phase. There is one observation per phase.

| Phase | Scan | VM advance | VM render | Bridge | Native layout | Uncached shaping | Native paint |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| First query | 25.749 | 308.077 | 685.852 | 140.598 | 0.914 | 2.380 | 31.259 |
| Warm query | 32.572 | 398.827 | 1280.919 | 234.831 | 1.051 | 0.030 | 2.228 |
| Edit final paragraph | 36.407 | 540.076 | 1387.902 | 252.245 | 1.288 | 0.090 | 2.200 |
| Apply word counts | 39.199 | 293.663 | 1061.980 | 213.027 | 1.318 | 1.400 | 3.969 |
| Undo word counts | 19.303 | 258.231 | 1024.261 | 216.050 | 0.840 | 0.000 | 2.086 |

Scan measures the time spent running the paragraph task, including
index maintenance, matching, result collection, section counts and
any synchronous host calls. It excludes the debounce and suspended
time. It is part of VM advance. VM render includes the process round
trip and encoding the window state. Shaping measures uncached lines
within layout and paint. These columns overlap. The worker spent more
time rendering and encoding successive results than scanning the text.
Thirty of 351 frames exceeded 8.333 ms on the software renderer.

An earlier run stopped because the agent tree trims trailing whitespace.
The driver now checks the displayed value and verifies the final newline
once the edit makes it internal. It rejects a trace with a missing last
slice even when all remaining sequence numbers are contiguous. To repeat
this measurement with the same private release target, run
`/usr/bin/python3 -IB tools/dev/otalk-notebook-trace`.

## Independent author run

A second agent used an extracted pilot and the guides in its archive. The
agent had worked on the examples. It did not open the supplied grouping
layer. It used an empty home, independent profiles and no model-specific
client. The elapsed times include reading, deciding what to write and
recovering from mistakes. A tool call can contain several CLI commands.
Bytes count the UTF-8 JSON lines in each direction. The longer row for
each task includes the shorter one.

| Task | Tool calls | Client requests | Bytes sent | Bytes received | Seconds |
| --- | ---: | ---: | ---: | ---: | ---: |
| Create, repair and verify Booklets | 9 | 7 | 1,826 | 14,892 | 100.491 |
| Booklets including inspection | 11 | 8 | 1,947 | 16,003 | 116.647 |
| First passing Hours grouping | 9 | 19 | 5,129 | 262,986 | 92.730 |
| Hours including Day and back to Project | 13 | 28 | 9,289 | 461,926 | 142.186 |
| Fresh profile audit of the finished layer | 1 | 4 | 3,217 | 61,922 | 2.442 |

The initial grouping key failed type checking. Converting the project
ID to text fixed it. The first passing version still assumed project
grouping in its check. Selecting Day exposed this. After repair all ten
checks passed in the fresh profile, and the original five permission
declarations were unchanged. The new app and its repair required no
Rust extensions. The exercise also exposed a difference in accepted
specification headings. The CLI and client now reject the same invalid
heading. A human author trial remains open.

## First archive

The December 26 x86_64 archive contains a release executable with SHA-256
`003e26944c2d9b1c9587aa2a4e95bea922a83cb0c92b780439df3e36ef9bbe94`.
The same machine, 120 Hz software renderer, four Atlas entries and
[driver](../../tools/dev/otalk-cost) ran three series of 25 changes.
All 75 changes overlapped typing. Every window presented the new version
and kept the note. Each five-second idle sample recorded zero CPU ticks
and zero context switches for the process tree.

Startup and the first layer are single observations. Times are in
milliseconds. RSS is in MiB. The two-window time ends at the later frame.

| Series | Windows | Startup | First layer | p50 | p95 | RSS before | RSS after |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Alternating | 1 | 418.4 | 136.8 | 143.3 | 152.5 | 199.5 | 218.8 |
| New | 1 | 413.9 | 151.7 | 144.2 | 167.8 | 200.1 | 218.3 |
| New | 2 | 425.9 | 177.2 | 164.3 | 185.2 | 217.8 | 270.0 |

For the 25 new edits in one window, compilation took a median 5.27 ms.
Validation, publishing the change and building the updated window took
much longer. Readiness includes compilation and checks. Layout and paint
fall within activation to submission. Each row has its own distribution.

| Stage | p50 | p95 |
| --- | ---: | ---: |
| Request to readiness | 64.10 | 90.52 |
| Compilation | 5.27 | 5.87 |
| Checks | 41.58 | 48.87 |
| Waiting for input to settle | 0.01 | 0.01 |
| Readiness to publication | 17.08 | 24.73 |
| Publication to start of window build | 0.09 | 0.22 |
| Window build | 31.74 | 37.98 |
| End of build to vote | 3.83 | 6.27 |
| Vote to activation | 2.71 | 4.41 |
| Activation to submission | 0.79 | 1.01 |
| Layout and paint | 0.61 | 0.75 |
| Submission to presentation | 21.12 | 25.57 |

The three series miss the proposed 100 ms p95. They measure a local
edit once its source is available. The [author run](#independent-author-run)
includes deciding what to change. Differences in machine load rule out
attributing the entire improvement since build 2 to one code change.

## Pilot binary

The pilot at `c2907aebb` uses a fresh copy of an empty SQLite schema
for each check. It starts longer checks early and reports the results in
source order. The worker writes a message and its header together. After
a successful single-app commit the data owner can reuse the compiled
binding if it has no imports and both the version and schema epoch
match. Rollbacks, previews, restores and joint updates retain their
existing behavior.

An intermediate binary measured 135.7, 176.7 and 174.9 ms at p95 for
the three series below. After fixing two invalid test fixtures we rebuilt
from the exact source used for the final dev suite. The packaged binary
has SHA-256 `c9a82266f9a6196620e5770195c0814998a1280fdbdf83176f269c476a789393`.
The one-minute load averaged 17.00 at the first start and 19.45 after
the last edit. Each series used 25 edits with typing and the same
[measurement method](#live-edits-on-december-26-2026). No edit missed
a frame acknowledgement or input overlap. Each of the three five-second
idle observations found zero CPU ticks and zero context switches.

| Series | Windows | Startup | First layer | p50 | p95 | RSS before | RSS after |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Alternating | 1 | 401.5 | 143.1 | 126.5 | 144.2 | 196.4 | 216.5 |
| New | 1 | 362.6 | 127.0 | 135.1 | 177.0 | 198.2 | 217.5 |
| New | 2 | 415.0 | 184.1 | 143.1 | 153.9 | 213.6 | 266.8 |

The new one-window series had a lower median and a higher p95 than
the first archive. Each p95 is the second-slowest of 25 observations.
The two-window sample ran separately. Its lower p95 does not show that
a second window makes an edit faster.

| Stage in one window | p50, ms | p95, ms |
| --- | ---: | ---: |
| Request to readiness | 56.08 | 70.19 |
| Compilation | 5.25 | 6.03 |
| Checks | 32.66 | 38.73 |
| Waiting for input to settle | 0.01 | 0.01 |
| Readiness to publication | 17.05 | 26.91 |
| Publication to start of window build | 0.08 | 0.11 |
| Window build | 30.14 | 40.03 |
| End of build to vote | 3.45 | 6.21 |
| Vote to activation | 3.23 | 9.52 |
| Activation to submission | 0.83 | 3.11 |
| Layout and paint | 0.65 | 2.92 |
| Submission to presentation | 21.43 | 28.35 |

Readiness includes compilation and checks. Layout and paint are part of
the work before submission. The proposed target remains unmet. Making
the parser faster alone would recover only a small part of the wait.
The next investigation should measure whether each window can prepare
an isolated worker while the owner binds its data, with no access to
that data until the owner accepts the binding.

### Paired repeat after our builds finished

We repeated the three series on the first archive and then the pilot.
Other work continued on the computer. Its one-minute load average at
the start, between binaries and at the end was 28.77, 26.61 and 20.98.
Each cell gives p50 / p95 in milliseconds across 25 edits. Publication
starts when window 1 reports readiness. With two windows the total
ends when the later frame appears.

| Source | Series | Windows | Checks | Publication | Edit to presentation |
| --- | --- | ---: | ---: | ---: | ---: |
| First archive | Alternating | 1 | 41.59 / 47.59 | 45.09 / 54.60 | 190.1 / 203.4 |
| Pilot | Alternating | 1 | 30.00 / 34.76 | 53.64 / 70.65 | 187.9 / 227.1 |
| First archive | New | 1 | 43.29 / 49.25 | 61.01 / 98.31 | 235.1 / 290.6 |
| Pilot | New | 1 | 31.81 / 36.72 | 47.38 / 65.12 | 184.9 / 205.3 |
| First archive | New | 2 | 43.68 / 51.68 | 54.55 / 74.93 | 235.5 / 261.1 |
| Pilot | New | 2 | 28.45 / 31.45 | 59.95 / 88.98 | 209.5 / 243.4 |

All 150 edits overlapped typing and reached the display. Each idle
observation recorded zero CPU ticks and zero context switches.
The check time fell in all three pairs. Publication time varied
substantially and the alternating series had a higher p95 on the
pilot. This comparison includes the load changes and disk activity
on the shared host. We cannot isolate any one optimization from
these timings.

## Second pilot build

We measured the same grouping rule through two paths. The command
path starts a new process for each change. The editor path keeps
`watch hours --apply` running and starts the clock just before renaming
the new layer into place. That includes the file notification and the
time Olo spends gathering related events. Both paths start with the
new source already written. Neither includes the time someone spends
deciding on the change or writing it.

The driver types in the focused note while the change is pending.
Each sample needs a keystroke before the first presentation. After
the compositor reports the revision, the driver reads the controls in
each window. It checks the week total, the order and subtotals of Atlas
and Ferry and, for new rules, how many entries exceeded the current
threshold. It also checks the exact note in the focused window.
For windows presented together, the lower window ID supplies the first
trace and the higher one supplies the last trace.

A first edit starts with a fresh profile, data service, window process,
desktop and check cache. The operating system's file cache stays warm.
The `--profiles` run repeats this setup for each pair of changes.
The first adds project grouping. The second reverses the groups and
counts the entries over five minutes. The longer series keep one
profile for all 25 changes after the first layer.

The new `save_overlap_us` measurement counts time shared by isolated
checks and the work to save and read back the draft, compose the source
and verify the inputs. It is part of check time. Readiness to publication
includes the wait for the other windows, the recovery marker, publication
and the draft history write. A window can compile its worker while the
owner binds the data. The worker waits for the owner to confirm the
revision before it runs. The editor path records the window phases
without separate compiler or check timings.

### Paired runs with a note in progress

The [earlier pilot](#pilot-binary) and [r2](EVIDENCE.md#second-pilot-archive)
used the same release build of the headless desktop. Each pair ran
consecutively in the order below. Load gives the one-minute load average
at the start and finish. Times are milliseconds. The first layer is a
single observation through the last window. Each following column gives
p50 / p95 over 25 more edits. All rows except “Returning” changed the
threshold on each edit. “Returning” alternated between two group orders.

| Build | Path | Windows | Load | First layer | First window | Last window |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Earlier | Command | 1 | 39.44 to 40.73 | 252.3 | 259.7 / 293.1 | 259.7 / 293.1 |
| r2 | Command | 1 | 40.73 to 40.23 | 220.1 | 223.1 / 283.0 | 223.1 / 283.0 |
| r2 | Command | 2 | 40.23 to 35.88 | 218.5 | 188.1 / 208.6 | 197.0 / 218.6 |
| Earlier | Command | 2 | 35.88 to 32.57 | 306.5 | 227.0 / 252.5 | 235.3 / 269.3 |
| Earlier | Editor | 2 | 32.57 to 33.83 | 279.8 | 251.8 / 293.0 | 260.8 / 310.4 |
| r2 | Editor | 2 | 34.24 to 35.33 | 219.7 | 182.8 / 242.5 | 191.0 / 251.1 |
| r2 | Returning | 1 | 35.33 to 37.76 | 165.6 | 173.7 / 205.2 | 173.7 / 205.2 |
| Earlier | Returning | 1 | 37.76 to 38.68 | 268.7 | 228.1 / 257.9 | 228.1 / 257.9 |
| Earlier | Editor | 1 | 38.68 to 41.04 | 288.6 | 268.6 / 312.2 | 268.6 / 312.2 |
| r2 | Editor | 1 | 41.04 to 43.16 | 199.9 | 189.9 / 217.9 | 189.9 / 217.9 |

All 260 edits overlapped input. The 364 window presentations matched
the requested behavior. In the ten five-second idle observations, the
app, watcher where present and their children had zero CPU ticks and
zero context switches. Other workloads included a build of Preferences.
The load was higher than in the earlier pilot's original run.
In all five pairs, r2 had the lower p95. We cannot tell how much of
the difference came from any one code change.

| One window, new command edits | Earlier p50 / p95 | r2 p50 / p95 |
| --- | ---: | ---: |
| Request to readiness | 101.2 / 119.9 | 69.8 / 95.1 |
| Compilation | 5.4 / 6.4 | 5.5 / 6.8 |
| Isolated checks | 38.9 / 43.3 | 34.8 / 40.3 |
| Checks during save and verification | No overlap | 23.4 / 30.7 |
| Readiness to publication | 78.0 / 96.5 | 80.0 / 124.3 |
| Window build | 42.2 / 57.0 | 32.4 / 52.0 |
| Vote to activation | 13.3 / 19.2 | 9.5 / 15.4 |
| Layout and paint | 0.8 / 1.2 | 0.7 / 1.3 |
| Submission to presentation | 16.9 / 19.9 | 17.5 / 24.8 |

**The proposed 100 ms p95 is still open.** Readiness to publication
alone exceeded it in the one-window command run. On the editor path
that interval took 38.2 / 43.8 ms. The editor already owns the working
file, so the host checks it again and skips the write back to that file.
We timed the remaining [file and directory syncs](#what-the-editor-watcher-waits-for)
separately.

### First use across 75 new profiles

Each row covers 25 new profiles on r2. We measured two changes per
profile, first adding the layer and then revising it once. Each cell
gives p50 / p95 in milliseconds. “First” and “last” refer to the
windows that displayed each edit first and last. With one window the
two times match.

| Path | Windows | Load | Add, first | Add, last | Revise, first | Revise, last |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Command | 2 | 43.16 to 31.66 | 215.9 / 287.4 | 233.4 / 295.8 | 207.7 / 283.6 | 226.0 / 294.0 |
| Command | 1 | 32.49 to 41.25 | 185.9 / 227.8 | 185.9 / 227.8 | 180.3 / 208.9 | 180.3 / 208.9 |
| Editor | 2 | 41.25 to 47.56 | 241.3 / 267.0 | 251.3 / 296.0 | 203.5 / 352.0 | 222.8 / 368.6 |

All 150 edits overlapped typing and produced the expected results
in all 250 window presentations. The 75 one-second idle observations
recorded zero CPU ticks and zero context switches. In the editor run,
revising the layer was faster at the median and slower at p95 than
adding it. With 25 profiles, the second-slowest observation sets the
p95. This run measures fresh app state with a warm OS file cache on
a busy machine.

### What the editor watcher waits for

We repeated the one-window editor run twice with typing and the same
r2 host. We sampled the watcher main thread's Linux `schedstat`
counters immediately before each save and after the reply. In the
first run we also timed that thread's `fsync` calls with `strace`.
We kept the results separate from the paired runs. The one-minute
load average went from 26.79 to 27.49 with tracing and from 26.34 to
25.75 without it. Each cell gives p50 / p95 in milliseconds for the
25 changes after the first layer.

| Elapsed time | Sync trace and counters | Counters alone |
| --- | ---: | ---: |
| Save to frame | 217.5 / 234.2 | 173.8 / 191.0 |
| Readiness to publication | 46.1 / 67.4 | 33.6 / 44.9 |
| Watcher CPU through reply | 22.6 / 24.4 | 14.5 / 15.6 |
| Watcher ready but waiting for CPU through reply | 11.2 / 17.7 | 2.6 / 4.4 |

In the trace, each save made nine file syncs and ten directory syncs
on this thread. Seven fell between readiness and publication. Together
those seven took 32.7 / 58.2 ms. They cover the recovery marker, the
revision, the directory holding the active receipt and the draft history.
The [receipt writer](../../crates/otalk-package/src/archive.rs) synced
the file itself on another thread.

The trace adds work, and a sync can include time waiting to run again.
The scheduler counters cover the watcher through its reply. They omit
the checks, receipt writer, window and desktop running elsewhere.
The [file watcher](../../crates/watch/src/lib.rs) also gathers events
for 25 ms. A change to that delay would affect other Olo apps. The
next experiment should keep the existing recovery and stale-save tests
and check which draft writes can share a durable commit.

## Third pilot build

We ran the [r3 executable](EVIDENCE.md#third-pilot-archive) and
[r2](EVIDENCE.md#second-pilot-archive) on the same 2560 × 1600
headless release desktop at 2× and 120 Hz. The host was the same
16-thread Core Ultra 7 356H running Linux 7.3.4-300.fc45.x86_64.
Other work continued on the machine. Load is the one-minute system
load average at the start and end of a series.

The [driver](../../tools/dev/otalk-cost) used the four Atlas time
entries and the [weekly totals layer](../../data/otalk/layers/weekly-totals.otalk).
It measured from the atomic rename in an editor or the launch of a
command through the compositor's presentation timestamp. It required
a keystroke before the first window presented, checked the exact note
after each edit and checked group order and totals in every window.
The times exclude writing an edit and any agent response time.

### Paired runs during typing

Every pair ran consecutively in the order shown. We alternated which
build went first. “First layer” is one observation through the last
window. The next two columns give the median and nearest-rank p95 of
the following 25 edits in milliseconds. “Returning” uses the command
to alternate two group orders. The other runs change the threshold on
every edit.

| Build | Path | Windows | Load | First layer | First window | Last window |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| r2 | Editor | 1 | 31.61 to 30.96 | 292.4 | 259.4 / 334.4 | 259.4 / 334.4 |
| r3 | Editor | 1 | 30.96 to 31.88 | 185.1 | 144.0 / 184.4 | 144.0 / 184.4 |
| r3 | Editor | 2 | 31.09 to 29.51 | 159.4 | 142.4 / 157.4 | 148.4 / 165.6 |
| r2 | Editor | 2 | 29.51 to 29.37 | 234.2 | 168.1 / 192.6 | 176.8 / 209.3 |
| r2 | Command | 1 | 29.37 to 27.21 | 185.9 | 172.5 / 201.9 | 172.5 / 201.9 |
| r3 | Command | 1 | 27.21 to 28.77 | 164.9 | 157.6 / 175.6 | 157.6 / 175.6 |
| r3 | Command | 2 | 28.77 to 28.12 | 205.9 | 173.9 / 215.2 | 182.7 / 227.8 |
| r2 | Command | 2 | 28.12 to 27.09 | 260.3 | 219.8 / 252.4 | 228.1 / 252.9 |
| r2 | Returning | 1 | 27.09 to 25.72 | 207.3 | 218.8 / 256.6 | 218.8 / 256.6 |
| r3 | Returning | 1 | 25.72 to 23.66 | 152.2 | 166.7 / 227.2 | 166.7 / 227.2 |

All 260 edits and 364 presentations passed the input and behavior
checks. Each r3 window used the empty worker started while voting,
182 times in total. In ten five-second observations at rest, the app,
watcher when present and their children recorded zero CPU ticks and
zero context switches.

The p95 fell in each pair. The variation between the two r2 editor
runs was substantial. The one-window r2 run spent 79.2 ms at the
median between readiness and publication. In the two-window run the
same interval took 34.4 ms. This limits what we can attribute to any
one change or infer about the cost of adding a second window.

### Where the editor spent time

Each column uses the last window to present each of the 25 edits.
The last two rows measure longer intervals directly. Percentiles for
individual stages do not add up to the percentile for the whole edit.

| Interval, ms (p50 / p95) | r2, one | r3, one | r2, two | r3, two |
| --- | ---: | ---: | ---: | ---: |
| Save to readiness | 103.2 / 143.4 | 45.9 / 67.6 | 73.6 / 81.2 | 44.4 / 54.3 |
| Readiness to publication | 79.2 / 101.9 | 39.0 / 58.3 | 34.4 / 53.7 | 33.4 / 45.4 |
| Window build | 37.4 / 46.3 | 25.7 / 33.9 | 28.8 / 31.7 | 25.3 / 31.7 |
| Vote to activation | 14.9 / 28.0 | 9.4 / 15.7 | 9.1 / 13.2 | 9.7 / 13.5 |
| Layout and paint | 0.6 / 1.4 | 0.7 / 1.4 | 0.9 / 2.5 | 1.0 / 2.9 |
| Submission to presentation | 18.4 / 27.8 | 19.0 / 24.5 | 22.9 / 45.2 | 25.1 / 33.2 |
| Save to publication | 182.6 / 238.0 | 84.1 / 111.1 | 108.2 / 127.6 | 78.4 / 95.5 |
| Publication to presentation | 76.6 / 99.5 | 60.0 / 72.9 | 65.6 / 85.4 | 65.5 / 88.2 |

In r3 a rename can start checks immediately. The 25 ms gathering
period still applies to writes in place. An update going straight to
the windows saves the ready and waiting events together. The
replacement worker can start without source or data while the host
publishes the revision. For a layered app without imports the data
service uses the same compiled program to check read ownership and
bind records. The worker still verifies the supplied source.

Even on r3 the one-window p95 from editor save to publication was
111.1 ms. Layout and paint took 1.4 ms at p95. A faster layout alone
cannot close this gap. A future change to the publication protocol
must still reject an edit superseded during the vote and recover from
each tested interruption.

### Two small experiments

On the r2 host a separate probe started a restricted worker and sent
it the same program each time. After a single warmup, 75 launches
took 8.054 / 19.542 ms through the greeting and a further
9.022 / 22.371 ms to receive the compilation reply. That supported
starting an empty worker during the vote. Cancellation tests confirmed
the host reaps a waiting child and keeps the original one.

In a separate release build we tried different numbers of check
workers. Across 25 paired edits with ten checks each, the median
wall time fell from 27.313 ms with four workers to 25.984 ms with
eight. Median combined CPU time rose from 73.412 to 110.968 ms. We
kept four. This experiment used its own offline dependency lock.
Neither small experiment measures a complete user edit.

### First use across 100 profiles

Each row covers 25 disposable profiles. We started a new desktop,
app, data service and watcher or command for each profile. The operating
system could still cache file contents. We added the layer, then revised
it once. Times are p50 / p95 in milliseconds. The final command group
overlapped the start of desktop layout checks on this machine.

| Path | Windows | Load | Add, first | Add, last | Revise, first | Revise, last |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Editor | 1 | 23.66 to 32.37 | 174.1 / 218.3 | 174.1 / 218.3 | 160.5 / 208.7 | 160.5 / 208.7 |
| Command | 1 | 32.37 to 37.81 | 227.4 / 262.2 | 227.4 / 262.2 | 219.5 / 276.9 | 219.5 / 276.9 |
| Editor | 2 | 37.81 to 35.16 | 213.8 / 262.0 | 233.0 / 284.4 | 207.3 / 241.0 | 224.7 / 257.9 |
| Command | 2 | 35.16 to 22.22 | 219.3 / 320.5 | 242.5 / 337.1 | 219.6 / 307.7 | 236.5 / 332.8 |

The first-use trials added 200 edits and 300 presentations. Every
window showed the expected revision, and the note retained each
character. All 300 used the waiting worker. Over 100 one-second
observations at rest, the tracked processes had zero CPU ticks and
zero context switches.

Across the paired and first-use runs, 330 edits used r3. Even the
fastest first presentation took 125.7 ms. These results support
keeping the experiment opt-in while we study the cost of committing
a revision on a quiet machine.

## Fourth pilot build

**The 100 ms target remains open.** On [r4](EVIDENCE.md#fourth-pilot-archive)
the first window showed 37 of 204 changes in under 100 ms. All
306 presentations showed the expected grouping and totals, and the
focused note kept every character. Each window used its waiting worker.
In 54 idle observations covering 70 seconds, the tracked processes
recorded zero CPU ticks and zero context switches.

We used the [same driver](../../tools/dev/otalk-cost), Atlas sample,
machine and 120 Hz headless display as the third pilot. We copied the
installed release desktop programs into the test directory. The
desktop build and machine load differed from the earlier paired runs.
Other work continued on the machine, including layout checks. These
times describe what we observed. They cannot isolate the effect of
either r4 fix.

### Editing while typing

The editor run starts at the rename of a complete layer file. The
command run includes starting the process. The first layer column
shows one observation through the last window. The next columns give
the median and nearest-rank p95 in milliseconds for the following 25
changes. Load is the one-minute system average at the start and end.

| Path | Windows | Load | First layer | First window | Last window |
| --- | ---: | ---: | ---: | ---: | ---: |
| Editor | 1 | 26.21 to 24.58 | 125.8 | 94.3 / 104.2 | 94.3 / 104.2 |
| Editor | 2 | 24.81 to 26.15 | 159.0 | 125.9 / 145.2 | 134.1 / 159.1 |
| Command | 1 | 24.58 to 23.47 | 114.2 | 118.1 / 185.5 | 118.1 / 185.5 |
| Command | 2 | 27.10 to 26.21 | 150.7 | 126.5 / 151.8 | 135.2 / 160.1 |

In the one-window editor run the median time from save to readiness
was 36.5 ms. Publication took another 14.0 ms, building the window
took 18.4 ms and submission to presentation took 15.4 ms. In the
two-window run the last window took 44.5, 22.0, 22.8 and 29.1 ms
respectively for those stages. Layout and paint took 0.7 and 1.1 ms
at the median. The driver measures each interval separately.

### First use in a new profile

Each row gives p50 / p95 in milliseconds across 25 fresh desktops,
app profiles and watchers. The editor installed a layer and revised
it once during typing. The OS could still cache files. An interrupted
two-window run stopped during its second profile. We set that run
aside and repeated all 25 profiles.

| Windows | Load | Add, first | Add, last | Revise, first | Revise, last |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 19.69 to 19.57 | 118.3 / 170.6 | 118.3 / 170.6 | 101.0 / 183.4 | 101.0 / 183.4 |
| 2 | 18.31 to 24.81 | 125.6 / 153.2 | 148.1 / 169.9 | 115.0 / 154.3 | 136.2 / 166.5 |

### Finding callers

When an app changes, the [data service](../../crates/otalk-store/src/apps.rs)
checks whether its callers can still compile. The old lookup loaded
every other active app's full version and parsed its source. The new
lookup scans each source for the provider name, parses possible matches
and loads a full version only for a confirmed caller. It still reads
each active source. A mention of an offer in a caption gives the parser
work but never makes the app a caller.

An isolated release test put the old and new lookups in the same
process. Each used the same SQLite connection, one provider, one
caller and the additional apps shown below. Each extra app had 120
state declarations and a 16 KiB metadata value. We alternated which
lookup ran first for 100 pairs per row. All 400 pairs returned the same
caller and version. Times are p50 / p95 in **microseconds** for
finding and loading callers, before recompiling them.

| Other apps | Earlier lookup | r4 lookup |
| ---: | ---: | ---: |
| 0 | 6.4 / 16.2 | 8.5 / 10.2 |
| 1 | 62.6 / 1522.8 | 9.8 / 34.2 |
| 16 | 986.5 / 2335.8 | 21.9 / 60.0 |
| 64 | 5340.1 / 11306.3 | 97.4 / 1040.2 |

### An experiment with the final vote

We reran r3 on a headless copy of the installed desktop programs.
Editor changes took 207.5 ms at p95 through one window and 198.0 ms
through both. In a separate
trace of 25 warm saves, the publisher's main thread spent a median
28.6 ms in seven file and directory syncs during publication. That
whole interval took 38.6 ms at the median. These syncs preserve the
recovery marker, revision, active receipt and draft history.

The final vote has a separate write. We tried syncing an unnamed file
containing the six bytes of `accept` while the windows prepared, then
linking it into place only after every window agreed. This ran on top
of the private window fix, before the caller lookup changed. We tested
both orders in pairs with 25 warm changes after the initial layer.

| Windows | First build in pair | Regular p95, last window (ms) | Early sync p95, last window (ms) |
| ---: | --- | ---: | ---: |
| 1 | Regular | 119.9 | 128.3 |
| 1 | Early sync | 117.4 | 115.5 |
| 2 | Early sync | 151.1 | 159.2 |
| 2 | Regular | 139.1 | 159.2 |

The earlier write shortened the median vote interval in three pairs.
The last-window p95 rose in three pairs. We kept the existing decision
protocol. The 208 experimental changes and the r3 diagnostic runs are
separate from the 204 changes measured on r4.

## Fifth pilot build

**The 100 ms target remains open.** The first window presented 73 of
308 changes in under 100 ms on [r5](EVIDENCE.md#fifth-pilot-archive).
All 462 presentations showed the expected project order and totals.
Every edit overlapped a keystroke and the note kept every character.
Every r5 window used its waiting worker. The tracked processes recorded
no CPU ticks or context switches in 58 idle observations over 90 seconds.

### Editing Hours on r4 and r5

The [driver](../../tools/dev/otalk-cost) timed two runs per build,
input method and window count on the same 120 Hz headless desktop
programs. Each run added weekly totals, then changed the rule 25 times
while typing in the note. Editor saves went through a running watcher.
Each command started a process. We reversed the order of the builds
in the second round and kept every observation.

Each cell gives p50 / p95 in milliseconds over the 50 changes after
the initial layer. We took nearest ranks from the individual edits.
“First” measures the time until one window showed the change.
“Last” measures the time until both windows showed it, or the same
interval as “First” for a single window.

| Path | Windows | r4 first | r4 last | r5 first | r5 last |
| --- | ---: | ---: | ---: | ---: | ---: |
| Editor | 1 | 100.6 / 134.1 | 100.6 / 134.1 | 96.5 / 134.8 | 96.5 / 134.8 |
| Editor | 2 | 98.6 / 122.3 | 108.1 / 132.4 | 95.9 / 125.8 | 105.7 / 134.4 |
| Command | 1 | 135.2 / 553.7 | 135.2 / 553.7 | 115.5 / 154.5 | 115.5 / 154.5 |
| Command | 2 | 132.0 / 186.4 | 140.4 / 194.7 | 131.1 / 186.3 | 143.2 / 196.5 |

The editor median fell slightly in both configurations. The first
frame at p95 took slightly longer on r5 in all four editor pairs.
The first r4 command run with one window had a p95 of 562.3 ms,
compared with 155.0 ms in the repeat. Builds and other work ran on
the same computer. These runs give no consistent evidence that
reducing work in the checks made an edit appear sooner.

For the last window to show each warm editor save on r5, the median
time to readiness was 38.7 ms with either window count. Publication
then took 13.3 ms with one window and 13.4 ms with two. Building
the window took 19.6 and 18.3 ms, and submission to presentation
took 15.3 and 23.8 ms. Each median describes a separate interval.

### Individual runs

Load gives the one-minute load average at the beginning and end.
Add gives the time until all windows showed the first layer. The
remaining columns give p50 / p95 for the 25 later changes. Times
are in milliseconds. In round 1 r4 ran first with one window and
r5 ran first with two.

| Build | Path | Windows | Round | Load | Add | First | Last |
| --- | --- | ---: | ---: | --- | ---: | ---: | ---: |
| r4 | Editor | 1 | 1 | 30.99 to 31.02 | 134.5 | 102.3 / 134.1 | 102.3 / 134.1 |
| r4 | Editor | 1 | 2 | 33.65 to 34.02 | 112.1 | 98.8 / 112.5 | 98.8 / 112.5 |
| r5 | Editor | 1 | 1 | 31.02 to 30.55 | 142.4 | 102.4 / 136.4 | 102.4 / 136.4 |
| r5 | Editor | 1 | 2 | 36.39 to 33.65 | 117.5 | 92.4 / 113.1 | 92.4 / 113.1 |
| r4 | Editor | 2 | 1 | 32.33 to 33.52 | 144.2 | 97.1 / 108.2 | 107.0 / 117.5 |
| r4 | Editor | 2 | 2 | 34.02 to 34.69 | 145.7 | 99.4 / 125.9 | 110.5 / 134.7 |
| r5 | Editor | 2 | 1 | 30.55 to 32.33 | 135.8 | 95.3 / 111.8 | 104.8 / 128.5 |
| r5 | Editor | 2 | 2 | 34.69 to 34.88 | 160.6 | 97.1 / 126.1 | 107.2 / 136.3 |
| r4 | Command | 1 | 1 | 35.93 to 36.83 | 147.9 | 136.6 / 562.3 | 136.6 / 562.3 |
| r4 | Command | 1 | 2 | 35.39 to 38.15 | 121.9 | 135.0 / 155.0 | 135.0 / 155.0 |
| r5 | Command | 1 | 1 | 36.83 to 34.31 | 110.6 | 118.2 / 165.2 | 118.2 / 165.2 |
| r5 | Command | 1 | 2 | 33.52 to 35.39 | 137.2 | 110.1 / 152.7 | 110.1 / 152.7 |
| r4 | Command | 2 | 1 | 32.63 to 30.99 | 173.9 | 126.8 / 154.0 | 135.3 / 163.4 |
| r4 | Command | 2 | 2 | 38.15 to 37.08 | 170.2 | 137.1 / 191.2 | 145.4 / 207.8 |
| r5 | Command | 2 | 1 | 34.31 to 32.63 | 153.1 | 126.5 / 188.2 | 134.9 / 203.0 |
| r5 | Command | 2 | 2 | 37.08 to 36.39 | 171.5 | 135.9 / 164.9 | 147.8 / 181.5 |

### First edits in 50 fresh profiles

Each row covers 25 new r5 desktops, profiles and watchers. With a
note in progress we added the layer and revised it once. The OS
could still cache files. Times are p50 / p95 in milliseconds.

| Windows | Load | Add, first | Add, last | Revise, first | Revise, last |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 34.88 to 26.50 | 146.0 / 163.0 | 146.0 / 163.0 | 117.4 / 160.7 | 117.4 / 160.7 |
| 2 | 26.50 to 39.50 | 151.5 / 196.2 | 170.2 / 229.5 | 137.4 / 172.3 | 148.7 / 189.0 |

### Work between checks

In a separate release test, the compiled Hours program with weekly
totals had ten checks and 1,269 instruction table entries. We timed
creating a new broker and dropping the old one on one thread. After
one warmup per method we alternated which method went first in 200
pairs. The p50 / p95 fell from 172.798 / 749.812 **microseconds** for
rebuilding the table to 0.584 / 1.530 microseconds for moving it.
This excludes starting a worker, preparing sample records and
running the checks.

In a separate run we traced writes to the check worker socket on
the two packaged executables. We ran each suite without a cached
result against the same Atlas profile with weekly totals installed.
The reports matched byte for byte. Across 29 checks the workers
made 315 fewer writes, a reduction of 17.3%. The live edit runs
above used no tracing.

| App | Checks | r4 writes | r5 writes |
| --- | ---: | ---: | ---: |
| Hours | 10 | 1,006 | 884 |
| Billing | 8 | 488 | 442 |
| Notebook | 11 | 322 | 175 |
| Total | 29 | 1,816 | 1,501 |
