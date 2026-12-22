# Ledger and Letters memory comparison

The [catalog runner](../tools/test-catalog-memory.py) exercises both real example applications with synthetic invoice data. It uses the same repositories, changed invoice footer, smoke checks, desktop approvals and HTTPS handoffs as the [three-environment test](../tools/test-catalog.py).

## Full comparison on 19 December 2026

**Passed.** The [full trace](catalog-full-2026-12-19.jsonl) from `a0026ed` records five fewer containers and 719.0 MiB less peak host memory with sharing. The shared layout ran first. Both layouts used fresh disposable VMs, identical traffic, a 60-second warm-up, a 30-second single-environment baseline and a 30-second loaded window. Invoice 42 matched in HTML and PDF.

| Measured quantity | Shared first | Dedicated second |
|---|---:|---:|
| Containers as environments opened | 6 → 7 → 10 | 6 → 9 → 15 |
| Ledger cold launch through handoff, seconds | 61.36 | 59.36 |
| Cold launch host peak, MiB | 2,688.9 | 2,805.1 |
| Warm-up host peak, MiB | 2,686.4 | 2,805.6 |
| Ledger alone, median host MiB | 2,122.6 | 2,626.3 |
| Three environments, median host MiB | 2,269.1 | 2,989.0 |
| Three environments, median guest working set MiB | 371.2 | 442.6 |
| Peak host footprint across all phases, MiB | 2,688.9 | 3,407.9 |
| Successful HTTPS identity probes | 259 | 273 |
| Host samples | 216 | 222 |

All 532 probes succeeded, macOS reported normal pressure on every sample and swap varied by 16 MiB across the pair. The longest gap between host readings was 1.52 seconds. The shared peak occurred at cold launch. The dedicated peak occurred while opening invoices. The single-environment baselines differed by 503.6 MiB. After subtracting each baseline from its own peak, the shared layout used **215.4 MiB less** above baseline. This comparison measures one workload and one run order. Host and guest numbers overlap.

## Smoke comparison on 18 December 2026

**The shared run used five fewer containers and peaked 322.7 MiB lower.** These are preliminary observations. The full run stopped during the first cold launch when macOS reported warning pressure. The [short comparison](catalog-smoke.jsonl) then completed with dedicated copies first. Both layouts recorded warning pressure throughout. Short sampling windows and competing builds prevent a release verdict.

| Measured quantity | Dedicated first | Shared second |
|---|---:|---:|
| Running service counts as environments opened | 6 → 9 → 15 | 6 → 7 → 10 |
| Ledger cold launch through handoff, seconds | 98.98 | 87.53 |
| Cold launch host peak, MiB | 1,738.8 | 1,712.6 |
| Ten-second warm-up host peak, MiB | 1,662.6 | 1,681.7 |
| Ledger alone, median host MiB | 1,655.3 | 1,668.1 |
| All three environments, median host MiB | 1,979.6 | 1,670.6 |
| Peak host footprint across all phases, MiB | 2,087.8 | 1,765.2 |
| All three environments, median guest working set MiB | 545.1 | 317.8 |
| Successful HTTPS identity probes | 155 / 155 | 123 / 123 |

Both layouts passed their three named checks, handoffs and invoice footer checks in HTML and PDF. The measured swap range across both layouts was 208 MiB. An independent replay of 329 monitor samples and 16 dashboard snapshots confirmed both summaries. Each disposable directory was removed after its VM exited. The trace identifies runner 87a8a63 and the signed bridge built from 34f7c6b. See the [subsequent full run](#full-comparison-on-19-december-2026) for the result under normal pressure.

## Full comparison retry

On 18 December 2026 the signed bridge from `330fb98` started another full run with sharing first. Both development builds and the previous test VMs had stopped. The Mac reported normal pressure and 17.41 GiB free at launch. The monitor recorded 32 normal samples during Ledger startup, then stopped when macOS reported warning pressure. At that point 15.35 GiB remained free, above the running test’s 10 GiB minimum.

The runner cleaned up the disposable VM and manager. The baseline and second layout never ran, so this attempt produced no comparison score.

The next full comparison failed its preflight at 22:47 MST. macOS reported warning pressure and 12.29 GiB free. The runner requires normal pressure and at least 17 GiB free. It started no VM and produced no score.

## Reproduce

Use a linked Mac checkout with the [catalog prerequisites](../docs/Example-catalog.md#repeat-the-checks), the current signed bridge and a cached Lighter archive in `dist/state/cache/lighter.tgz`. Run each command separately with a new output file. Use `--binary PATH` to select another signed development build with its adjacent runtime cache.

```sh
python3 tools/test-memory-report.py
python3 tools/test-catalog-memory.py --watch 240 --output target/pressure.jsonl
python3 tools/test-catalog-memory.py --smoke --output target/catalog-smoke.jsonl
python3 tools/test-catalog-memory.py --measure --output target/catalog-shared-first.jsonl
python3 tools/test-catalog-memory.py --measure --duplicated-first --output target/catalog-duplicated-first.jsonl
```

The first command runs unit tests. The watcher runs a disposable manager without booting a VM. It samples real macOS pressure immediately before and after each Ledger plan. It discards a decision if the level changes during the request. Normal and warning permit a plan with enough headroom. Critical must return a `CAPACITY` blocker citing macOS pressure. At the first reading and each level change, the watcher also lowers the disposable workload limit from 5,120 to 1,024 MiB, submits the 1,920 MiB plan and checks that the manager refuses with the correct 896 MiB shortfall. It restores the default after each refusal. Its manager has no runtime archive and it never tries to create pressure.

Use `--smoke` to check the procedure only. It shortens warm-up, baseline and loaded sampling to ten seconds each and the settling window to five. It tolerates warning pressure and always withholds the verdict. Critical or unknown pressure stops the test.

Run full measurements on a quiet Mac. Each layout uses a fresh disposable VM. The manager must exit before the next layout starts. Each launch requires normal pressure and at least 17 GiB free on the temporary volume. The monitor rejects non-normal pressure, less than 10 GiB free, a sampling gap of four seconds or a failed peer probe. Require a successful exit and a final summary. A combined swap range over 512 MiB withholds the lower-peak verdict.

## Read the trace

| Stage | Traffic and timing | Shared containers | Full copies |
|---|---|---:|---:|
| Cold start | Launch Ledger main through smoke check and handoff | 6 | 6 |
| Warm and baseline | Warm for 60 seconds, then measure for 30 seconds | 6 | 6 |
| Letters | Launch and sample for five seconds | 7 | 9 |
| Ledger invoices | Launch, settle for ten seconds and measure for 30 seconds | 10 | 15 |

The full-copy policy creates distinct machine IDs for Letters' PDF renderer and database, plus the invoices database and cache. The invoices asset service runs privately. Digests, adapters, application sources and the private invoice renderer are identical in both layouts.

- Each second the monitor checks every ready environment's HTML identity and measures pressure, system swap and the physical footprint of this VM's Lighter process and direct Lighter children. The host peak includes transitions and startup from the first measurable process tree. Short spikes can fall between readings.
- Repeated dashboard snapshots verify the expected service counts with no unattributed containers. Guest working sets and host footprint overlap. Keep their totals separate. Both Ledger views must match their expected footer in extracted PDF text.
- Compare absolute peaks and single-checkout medians. The adjusted difference subtracts each layout's own baseline before comparing peaks. Savings subtract shared from duplicated. The [paired fixture](Paired-memory.md) separately tests memory return after sleep.

## Admission on 18 December 2026

The [three-minute trace](catalog-admission.jsonl) used the signed bridge built from the integrated 34f7c6b sources on Apple silicon with macOS 27.2.1. The watcher in ab0fbbb was running from a checkout at 6fda20c with the pending watcher changes. No VM started.

- Real pressure moved from warning to normal, back to warning and then normal again. The manager allowed all 27 plans with stable readings, 14 at normal pressure and 13 at warning. One additional plan crossed a level change and was excluded.
- All four submissions after lowering the disposable budget returned `CAPACITY` with the exact 896 MiB shortfall, twice at each pressure level. Subsequent plans were allowed again with restored headroom.
- The Mac never reported critical pressure. These observations verify the plan and budget recheck during natural changes between normal and warning. A real critical-pressure refusal remains unverified.

<a id="protected-preview-admission"></a>

## Protected environment admission

On 18 December 2026 the [live admission test](../tools/test-start-recovery.py) used the signed bridge built from `330fb98` on Apple silicon with macOS 27.2.1. It ran two synthetic Compose checkouts in one disposable Lighter VM. Each decision was bracketed by real macOS pressure readings. Only decisions with matching readings count toward observations at a given pressure level.

The test plans a second checkout with a private PDF service, lowers only the disposable manager’s workload limit from 5,120 to 512 MiB and submits that plan. It compares the refusal against the dashboard’s available memory, then restores the limit. Before and after each refusal and after restoring the limit, it verifies the serving checkout’s HTTPS response, container IDs and start times, URL, lease holder and expiry, pin and review deadline. The waiting checkout must have no lease and create no containers.

**All 18 plans were allowed at the default budget.** During the 120-second run, every constrained submission returned `CAPACITY` with 384 MiB requested, 128 MiB available and an exact 256 MiB shortfall. The original environment passed all protection and identity checks. After the last limit restoration, the same refused plan started successfully. Both environments served HTTPS using distinct PDF services. The original environment still passed after its peer slept. The disposable VM, manager and test directory were removed.

macOS reported warning pressure throughout the sampled decisions. This run verified recovery from the manager’s budget limit. A live critical-pressure refusal and recovery remain open.

To repeat on a Mac with trusted local HTTPS, at least 16 GiB free and a cached Lighter archive, run the following command from a built linked checkout. Use `--cache PATH` to select an existing archive. The test leaves the system clock and host pressure settings alone.

```sh
python3 tools/test-start-recovery.py --pressure-seconds 120
```

## Idle reclamation with a protected peer

On 18 December 2026 the [live test](../tools/test-start-recovery.py) at `9a8731e` held Ledger with a lease, pin and review. Invoices shared Ledger’s renderer, released its own lease and stayed pinned through 901 real seconds of inactivity. The test checked Ledger at 300, 600 and 901 seconds. The pressure monitor took 183 readings. All reported warning pressure and the lowest available disk space was 10.45 GiB.

At a disposable workload limit of 704 MiB, a third checkout requested 384 MiB for a private app and renderer.

| State | Actual headroom | Start result |
|---|---:|---|
| Both checkouts protected | 64 MiB | Refused, 320 MiB short |
| Invoices unpinned, after planning | 64 MiB | Plan projected 320 MiB available after sleep |
| Same start after reclaiming Invoices | 320 MiB | Refused, 64 MiB short |
| Limit restored to 5,120 MiB | 4,736 MiB | Same plan started with a private renderer |

**Only the idle web container slept.** Unpinning, planning and retrying took 1.27 seconds and ended 1.86 seconds before the next automatic idle check. Ledger’s container identities, start times, HTTPS response, timed review, pin and renewed lease survived. The successful retry served both environments. The test shut down the temporary manager and VM and removed its directory.

Run `python3 tools/test-start-recovery.py --reclaim` in a built checkout with the cached runtime and trusted HTTPS. This small fixture checks for 13 GiB free before starting, then checks the 10 GiB disk floor and host pressure at least every five seconds during the idle wait. These observations cover a change in the manager’s budget under warning pressure.

The [four-minute follow-up](pressure-after-reclamation.jsonl) ran after the disposable VM and all four linked desktop builds had stopped. All 44 Ledger plans observed warning pressure. A 1,024 MiB budget correctly blocked the 1,920 MiB request with an 896 MiB shortfall. The host never returned to normal pressure during this check, so no new paired comparison could qualify.
