# Cradle Build verification

Measured on an Apple silicon Mac with 32 GiB of physical memory on December 17, 2026, local time. This run used Lighter 0.13.11 in cooperative mode, Docker 28.3.3 in the guest, three virtual CPUs, a 4 GiB ceiling and an 8 GiB sparse disk. The engine had no host folder shares.

## Does memory come back while another stack is active?

**Yes, in this fixture.** The lowest observed recovery was 99.3% over two minutes. The steady service and its PDF dependency returned their original identities in 526 of 526 probes. The lab kept the VM running across all five trials.

| Trial | Baseline MiB | Loaded MiB | Final MiB | Recovery |
| --- | ---: | ---: | ---: | ---: |
| 1 | 425.3 | 1,471.0 | 416.2 | 100.0% |
| 2 | 413.9 | 1,462.1 | 408.5 | 100.0% |
| 3 | 406.0 | 1,449.1 | 401.4 | 100.0% |
| 4 | 400.3 | 1,457.3 | 405.3 | 99.5% |
| 5 | 403.5 | 1,454.8 | 411.3 | 99.3% |

The lab warmed a steady application and shared provider for a minute. A second container on its own Docker network touched and held 1 GiB of anonymous memory, called the same provider and then exited through forced removal of that disposable container. The first application remained live. The runner sampled the combined macOS physical footprint of the Lighter machine and its child every two seconds, along with memory pressure, system swap usage and the response check.

The table uses the median of each 30-second baseline and loaded window and of the last 30 seconds of the 120-second recovery window. Recovery equals the drop from loaded to final footprint divided by growth from baseline to loaded. Display values stop at 100% because normal variation can put the final value slightly below baseline. The raw ratios are preserved. Each trial exceeded the 750 MiB minimum increase. Median recovery exceeded the proposed 80% threshold.

**Limitations.** All 526 readings showed warning pressure. System swap ranged from 16,589.81 to 17,409.12 MiB, a spread of 819.31 MiB. The original summary checked only the recovery percentage. The [recalculated summary](memory.json) keeps every observation and marks this run preliminary. It predates the wake probes. New runs must recover at least 80% with normal pressure, a swap range of at most 512 MiB and five successful wake checks. The [quiet-machine qualification](../docs/Engineering.md#capacity-and-memory-return) remains open. The machine was also compiling code, so the study is preliminary. The metric measures memory charged to the runtime processes. It does not measure a change in all free system memory. A controlled rerun on a quiet machine with real project workloads is still needed. The test does not compare other runtimes or establish graceful database shutdown.

- [Raw two-second samples](footprint.csv)
- [Calculated memory results](memory.json)
- [Rust summarizer](../apps/cradle-build/src/study.rs)
- [Shared and duplicated provider trials with wake checks](Paired-memory.md)
- [Ledger and Letters baseline, warm-up and peak host memory](Catalog-memory.md)

## Five wakes on 18 December 2026

**All five wakes restored the private volume marker.** All 531 probes returned the original steady app and PDF provider identities. The [raw recording](recovery-2026-12-18.csv) includes one wake sample per trial. The [runner](../apps/cradle-build/src/qualification.rs) writes that sample only after a fresh container reads the saved marker and calls the expected provider.

The signed app built from `ec1d85c` ran with the same Lighter version and VM settings as the earlier study. No Cradle builds or other test VMs ran alongside it. Pressure stayed normal during the 60-second warm-up and the first 30-second baseline. The five 1 GiB loads increased the median footprint by 995.8 to 1,043.7 MiB.

**The run did not qualify for a recovery score.** The Mac reported normal pressure on 405 samples and warning pressure on 126. Swap ranged from 10,935.06 to 11,707.50 MiB, a spread of 772.44 MiB. The summarizer rejected the pressure change. The release test requires normal pressure throughout and a spread no greater than 512 MiB.

A [second full run](recovery-retry-2026-12-18.csv) used the independently signed qualification build after all four linked apps had stopped. All 531 probes and five wakes passed again. The Mac reported warning pressure on 497 samples. Swap varied by 671.69 MiB. Neither run qualifies for a recovery score.

## Five wakes on 19 December 2026

**Passed.** The [full 1 GiB study](recovery-2026-12-19.csv) at `b5137b6` recorded 531 successful probes under normal pressure. The host's swap range was 448 MiB. All five replacement containers recovered the volume marker, and the original app and its provider remained available. Median recovery after 120 seconds was 100% under the capped scoring rule. The lowest growth exceeded 1,034 MiB.

| Trial | Baseline MiB | Loaded MiB | Final MiB | Recovery |
| --- | ---: | ---: | ---: | ---: |
| 1 | 439.2 | 1495.5 | 437.5 | 100.00% |
| 2 | 433.4 | 1476.0 | 419.8 | 100.00% |
| 3 | 438.9 | 1481.2 | 438.3 | 100.00% |
| 4 | 438.4 | 1482.2 | 440.7 | 99.78% |
| 5 | 441.8 | 1476.5 | 440.5 | 100.00% |

The host had about 23 GiB free after closing desktop apps and clearing package caches. No builds or other test VMs ran during the measurement. The comparison between shared and duplicated providers has its own [test protocol](Paired-memory.md).

## Does the right dependency answer?

The [native run](native.json) and [container run](containers.json) both observed 6 → 7 → 10 → 7 → 10 → 7 → 3 → 0 running services. Each started and stopped 13 service instances in total. Ten concurrent requests acquired separate leases on one stack. Replaying a request preserved its lease. Two simultaneous visits woke the sleeping invoices checkout once.

The native test uses process IDs and exercises a secure WebSocket across certificate rotation. Container markers come from Linux-generated UUIDs because the same process number can repeat inside different containers. The container test verified a saved marker in a named volume after replacing the private web service. In the JSON, `wss` records whether the WebSocket test ran. The container run covers HTTPS only.

Both tests reserved a loopback port to force a collision, verified another listener was selected, rejected untrusted and expired certificates and mismatched hosts, and verified a fresh leaf at the same address. The logical clock accelerated the idle and review periods. Certificate rotation was triggered by the test. Browser trust, long-term automatic renewal and real agent sessions remain unverified.

## Reproduce

Use the app controls described in [the root README](../README.md). For headless verification, the bundled executable accepts `--test`, `--containers`, `--ui-test`, `--study` and `--summarize`. The first two print a JSON recording. The study writes CSV on standard output and diagnostics on standard error. The summarizer reads CSV from standard input. `--study-smoke` runs one shortened startup and cleanup check and cannot produce a qualifying study.
