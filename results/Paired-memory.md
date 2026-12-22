# Shared and duplicated providers in Cradle Build

The [paired runner](../crates/engine/examples/paired-memory/main.rs) compares two simulated worktrees on a disposable Cradle engine. It measures the cost of a second copy of **one** provider and tracks what the host retains across sleeps. It uses the embedded Linux fixture, separate Docker networks and a named volume. It never enrolls a checkout or connects to a project manager.

## Both run orders on 19 December 2026

**Passed.** Both full comparisons at `a0026ed` finished with normal pressure, all 10,150 probes successful and the original volume marker verified on all 40 wakes. Each layout ran ten 1 GiB sleep and wake cycles per order. Both comparisons used Lighter 0.13.11 and guest Docker 28.3.3 on the same 32 GiB Apple silicon Mac.

| Run order | Probes | Smallest growth MiB | Swap range MiB | Shared median recovery | Duplicated median recovery | Peak saved by sharing MiB |
|---|---:|---:|---:|---:|---:|---:|
| [Shared first](soak-shared-first-2026-12-19.json) | 5,076 | 1,032.5 | 56.1 | 99.98% | 100.00% | 123.5 |
| [Duplicated first](soak-duplicated-first-2026-12-19.json) | 5,074 | 1,033.4 | 24.0 | 99.93% | 100.00% | 107.4 |

Two incomplete reverse-order attempts are excluded. During wake two a survivor probe missed its one-second deadline. The next attempt stayed at normal pressure, but system swap use fell by 1,212.8 MiB. That exceeded the 512 MiB limit, so the run was stopped and restarted from the beginning. No samples were combined across attempts.

These figures describe the two-worktree fixture. The [Ledger and Letters comparison](Catalog-memory.md#full-comparison-on-19-december-2026) uses three application environments and measures startup as well as steady usage.

## Reproduce

Use an Apple silicon Mac with the [lab build prerequisites](../README.md) and Docker CLI. The Linux target must be installed or staged under the checkout's Cargo target directory by the lab build. Run from the checkout root. Keep the raw files under the ignored `target/` directory.

```sh
export CARGO_TARGET_DIR="$PWD/target" MACOSX_DEPLOYMENT_TARGET=15.0 CRADLE_REQUIRE_GUEST=1
cargo test --locked --release -p cradle-engine --example paired-memory
cargo build --locked --release -p cradle-engine --example paired-memory
study="$CARGO_TARGET_DIR/release/examples/paired-memory"
"$study" --smoke > target/memory-smoke.jsonl
tail -n 1 target/memory-smoke.jsonl | python3 -m json.tool
```

The runner uses Cradle's verified Lighter 0.13.11 release. To reuse a cached archive, append its path after all flags, for example `"$study" --smoke target/lighter-0.13.11-arm64.tar.gz`. Otherwise each VM boot downloads it. Each layout gets a fresh cooperative VM with three vCPUs, a 4 GiB ceiling, no host shares and a private socket. The runner shuts down one VM before starting the other. Ctrl-C cancels the comparison and requests cleanup.

On a quiet machine, allow about 85–90 minutes per full pair. Run the reverse order in another quiet interval to check for order effects. Save separate outputs and record the checkout revision with the results.

```sh
"$study" --soak > target/memory-shared-first.jsonl
"$study" --soak --duplicated-first > target/memory-duplicated-first.jsonl
```

## What stays constant

The steady app holds 12 MiB and calls a PDF provider. The feature app touches anonymous pages and calls the same service alias. Only provider placement changes. In the shared layout the original provider joins both networks. In the duplicated layout a second provider starts and sleeps with the feature. Both use the same image and allocation per copy.

| Phase | Full duration | Shared containers | Duplicated containers |
| --- | ---: | ---: | ---: |
| Warm the steady app and provider | 60 s | 2 | 2 |
| Record a single-worktree baseline | 30 s | 2 | 2 |
| Start the feature and settle for 10 s before the loaded window | 40 s | 3 | 4 |
| Sleep the feature and any private provider | 120 s | 2 | 2 |
| Wake and settle both worktrees | 120 s | 3 | 4 |

The full run repeats the last two phases ten times per layout with 1,024 MiB in the feature and 96 MiB per provider. Smoke mode uses two cycles, two seconds per phase, 32 MiB in the feature and 8 MiB per provider. Sleep removes disposable containers by ID. Replacements must read the original marker from the surviving volume. Wake time includes provider creation if needed, forwarding, route verification and the volume check.

## Read the trace

Each line is JSON. A layout record begins each VM's trace. The final `comparison` appears only after both layouts complete and clean up. Require a successful exit and the final record. A completed run can still be noisy.

- Once per second an independent loop checks the original app **and** provider response markers, including during transitions. It records latency, system swap use, macOS pressure and host physical footprint. Critical or unknown pressure, a failed probe or a monitoring interruption aborts the run.
- Every two seconds during each phase, the [recorder](../crates/engine/examples/paired-memory/observe.rs) samples host footprint alongside per-container working sets. The [engine meter](../crates/engine/src/usage.rs) counts Lighter and its direct Lighter children on macOS. Inside the VM it subtracts inactive file cache from usage. The recorder requires the same expected container IDs before and after reading the counters. **Host and container bytes overlap. Never add them.**
- The [summary](../crates/engine/examples/paired-memory/report.rs) uses the last 30 seconds of each full phase, including both endpoints. It reports absolute medians, peaks and first-to-last wake drift. The host peak takes all sampled values from warm-up through the final wake, including transitions. It excludes VM boot and initial steady-service creation. Short spikes can fall between samples.
- Differences always subtract shared from duplicated. `peak_above_single_mib` first subtracts each layout's own single-worktree median from its host peak. `median_paired_wake_host_mib` matches wakes by cycle number. Check absolute peaks, baseline differences and both run orders before interpreting a difference.
- Recovery divides the drop from the preceding loaded or awake median to the asleep median by growth from the preceding single-worktree median. For cycle one that baseline is the initial single reading. Later cycles use the preceding sleep. Raw ratios remain visible. The summary caps each at 0–100% before taking the median.

The runner withholds an arm's median recovery and 80% check for smoke, any full cycle growing less than 750 MiB, warning pressure or a system swap range over 512 MiB. The warning and swap screens are conservative study choices. A pair also needs a combined swap range at most 512 MiB for `clean_soak`. This flag describes sample quality. The [runtime target](../docs/Engineering.md#capacity-and-memory-return) and real savings test require separate interpretation.

## Verification on 18 December 2026

Two bounded smoke checks ran on a 32 GiB Apple silicon Mac with macOS 27.2.1 and guest Docker 28.3.3. Shared-first exercised 32 survivor probes. After tightening counter validation and recording wake durations in the trace, duplicated-first exercised another 36. All 68 probes matched the original identities. All eight wakes restored their initial volume markers. The observed counts matched the table in both orders. Independent checks of the traces reproduced phase medians, container totals and host peaks. All four temporary VM processes exited.

Pressure stayed at warning level (code 2). System swap ranged over 435.25 MiB in the first pair and 933.75 MiB in the second. Both comparisons withheld recovery scores. These short runs verify the procedure only.

## Extended measurement · 18 December 2026

**The full duplicated-first pair completed under warning pressure.** All 5,089 survivor probes passed and all 20 wakes restored the volume marker. The shared layout used one fewer loaded container. Its observed host peak was 115.6 MiB lower. These are measurements of one simulated provider. They do not establish savings for a full application.

The [comparison record](soak-duplicated-first.json) includes both sets of ten cycles and all phase summaries. The runner source matches commit `526f37f`. Each layout used a fresh VM. The machine was a 32 GiB Apple silicon Mac running macOS 27.2.1 with Lighter 0.13.11 and guest Docker 28.3.3. Builds and unrelated test VMs were kept out of the measurement window. Existing user workloads continued running.

| Metric | Duplicated first | Shared second |
|---|---:|---:|
| Loaded containers | 4 | 3 |
| Warm-up median, MiB | 534.7 | 537.5 |
| Single-worktree median, MiB | 535.2 | 538.4 |
| Initial loaded median, MiB | 1,707.1 | 1,590.0 |
| Peak host footprint, MiB | 1,708.5 | 1,592.9 |
| Median released per sleep, MiB | 1,159.2 | 1,051.8 |
| Median wake, seconds | 0.86 | 0.70 |
| Last wake minus first wake, MiB | −14.5 | −21.0 |
| Successful probes | 2,545 | 2,544 |
| System swap range, MiB | 2,122.2 | 1,849.2 |

The combined swap range was 2,181.1 MiB, beyond the 512 MiB limit. Both layouts recorded warning pressure. The runner withheld both recovery scores and the 80% checks. An independent pass over the samples reproduced the phase medians, container counts, peaks and survivor totals.

An earlier shared-first run aborted during its ninth wake when monitoring missed the sampling deadline. Its 2,265 recorded probes succeeded. The swap range reached 5,320.7 MiB. The incomplete trace is excluded from all comparisons.

**Scope.** The later full pairs qualify this fixture under normal pressure. This fixture cannot rule out a leak or verify graceful shutdown of a database.
