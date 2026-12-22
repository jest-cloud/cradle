# Run Ledger and Letters

The two example applications demonstrate the [three-environment workflow](#worked-example). Ledger displays invoice 42 and generates a PDF. Letters uses the same PDF service and rejects the private invoice renderer. The shared Gotenberg service merges a sample invoice and payment slip within a 128 MiB service budget. The private Node renderer generates a sample invoice directly. Both samples use fixed content. Their database credentials come from Cradle, and the [adapter test](../apps/devstack-mcp/src/runtime/tenant_test.rs) exercises actual database reads and writes.

## Worked example

These are modeled allocations from [the catalog](../examples/machine.toml), [Ledger](../examples/ledger/cradle.toml) and [Letters](../examples/letters/cradle.toml). Counts cover service containers only and assume warm images with no transient build cost. The memory estimates are inputs to admission tests. See [measured results](../results/Paired-memory.md) for performance data.

| Event, in order | Newly started services | Additional MiB | Running count |
|---|---|---:|---:|
| Ledger main opens | Web, API, assets, renderer, MongoDB, Redis | 1,408 | 6 |
| Letters opens | Letters web, reusing renderer and MongoDB | 320 | 7 |
| Ledger invoices changes PDF | Web, API and private renderer | 896 | 10 |
| Invoices sleeps | Its three private containers stop | −896 | 7 |
| Main sleeps and grace expires | Ledger web, API, assets and Redis stop | −896 | 3 |
| Letters sleeps and grace expires | Letters web, renderer and MongoDB stop | −832 | 0 |

With no private renderer the third environment would add 768 MiB. If two agents open the same environment with an identical plan, they share its containers and receive separate leases. The count must stay unchanged when the first agent leaves.

## Review configuration

1. Use a separate Cradle development build with an empty manager for the example. [Set up the runtime](Desktop-controls.md) and confirm that local HTTPS is available.
2. In **Projects → Settings → Edit machine catalog**, review the [example catalog](../examples/machine.toml). For an empty manager, Cradle proposes these entries. If you have an existing catalog, review the proposed provider changes individually before including them. Choose **Review changes**, then **Approve and save catalog**.
3. Prepare two local Git repositories named `ledger` and `letters` from the source directories for [Ledger](../examples/ledger/compose.yaml) and [Letters](../examples/letters/compose.yaml). Commit their files on `main`, preserving executable bits. Create a linked checkout of Ledger on a branch named `invoices`.
4. Edit the footer constant in the invoices checkout’s [private renderer](../examples/ledger/pdf/server.cjs). Keep the main checkout unchanged. The renderer uses the same service alias on each network.
5. Review each `cradle.toml` in **Edit project policy**. Review and approve any changes separately. Saving a file leaves running environments alone. Use **Add checkout** for each Git root to approve the effective placements and named checks.
6. Start Ledger main, Letters, then Ledger invoices. Run the smoke check in each. Compare the HTML and **Download PDF** on both Ledger pages. Only invoices should have the new footer. Check that Letters still reports the shared renderer.

## What the review covers

- **Project policy** writes only `cradle.toml` in the selected Git root. Compose remains unchanged. A file, catalog or build input that changes after review invalidates confirmation. The desktop obtains the destination from its folder picker.
- **Machine catalog** writes only `machine.toml` in the manager’s private state. The project cannot edit this catalog through MCP. Cradle checks image digests, ports, adapter types, cost and readiness. A provider with a changed definition gets a new identity. The catalog’s example budget illustrates the larger machine in the spec. Set actual admission limits in Settings.
- **Credentials** are generated locally. Do not put passwords or administration keys in either TOML file. A normal shared database process gives each checkout its own namespace. Sharing a mutable dataset requires a separate desktop approval for both consumers.
- **Private placement** compares a checkout with the primary checkout’s current commit. The revision is part of approval. Exact paths and directory patterns ending in `/**` are supported. A matching untracked file blocks reuse until it is reviewed and added to Git. A changed renderer uses a tracked local Dockerfile. Its callers become private in dependency order. Unknown or unsafe definitions block the plan.
- **Build inputs** come from a private copy of reviewed tracked files. Ordinary untracked files never enter the image. A dirty tracked input requires a new review. Fresh source approval and a deliberate application of the new placement are separate operations.
- **Checks** use declared argument lists on private containers. The example images include the `timeout` utility for the guest deadline. HTTP readiness probes require curl, wget or Node inside the image. A local build needs a digest-pinned base and may not fetch dependencies during build.

## Repeat the checks

After building the linked checkout, run the commands below with Python 3.11 or later, jsonschema and the `pdftotext` utility available. The live test uses a disposable manager, local grants and the already trusted certificate authority. It needs enough free disk for the images and network access on the first pull.

```sh
python3 tools/test-detached-inputs.py
python3 tools/test-catalog.py
```

The [live test](../tools/test-catalog.py) creates both repositories and the linked checkout itself. It compares the handoff addresses with the dashboard and extracts the text of both generated PDFs. Sleeping invoices must leave both other environments available.
