# Prepare caller and K3 configs for an isolated Rust candidate

Run from a private staging area using read-only snapshots from **one node**. The script only produces a new directory containing `rules.json` and `callers.json`. It does not read service environment variables, resolve hosts, connect to backends, generate credentials, or install files. Directory mode is 0700; file mode is 0600. Keep inputs, output, and evidence references outside Git. Use a different output directory for each run.

    python3 scripts/prepare_ingress_candidate.py \
      --base-rules /private/staging/reviewed-rust-rules.json \
      --legacy-rules /private/staging/original-plain-rules.json \
      --old-callers /private/staging/old-callers.json \
      --review /private/staging/owner-review.json \
      --out-dir /private/staging/candidate-01

- **Base rules**: already validated Rust rules with explicit routes and bindings for the other models. This tool does not qualify those models or port arbitrary Python rules. Other routes, bindings and aliases are copied unchanged. If a public catalog is configured, K3 is added to it; ACLs still filter the catalog.
- **Original plain rules**: the pre-delegation rules used to serve K3. The enabled route must match the separately reviewed destination exactly (including pool order). If K3 had no explicit route, the tool accepts only a K3 catalog entry plus a configured, reviewed old `default_route`. An absent route, an implicit process default, or a route currently delegated to another shim is insufficient. Obtain the governing original config before proceeding.
- **Old callers**: the old `{"auth_fail_status":403,"callers":{...}}` registry, with only SHA-256 hashes. An omitted listener list has the old registry's documented default of plain only. An observation of traffic on plain is not a registry entry. If there is no authoritative inventory for a principal, leave that traffic on the old ingress; adding principals requires a separate authorization process.
- **Review**: see [the synthetic example](../configs/ingress-candidate-review.example.json). Every original caller name needs a review reference. Set `"hold":true` to leave the caller out. For an enabled identity, supply a `complete` object only for missing facts: direct source CIDRs, hash(es), an explicit keyless decision, exact paths and bound canonical model IDs. An empty path/model list means deny all. Existing nonempty fields and deny lists cannot be widened. Missing path or model lists block preparation. Authentication additions are limited to plain-only rows. An explicit keyless policy grants access to **every** peer in its CIDR; use only with evidence of exclusive ownership and review the actual peer after NAT. Logs, route availability, adjacent channel policies, and the set of TLS callers do not establish these rights.

For standalone K3, review the original destination, namespace, version and caller scope. Select `kimi-k3-legacy-chat-v1` explicitly and list only `chat/completions`. The generator checks the old K3 Chat rules and sampling defaults, then emits a separate native legacy binding with `id=kimi-k3`, generic family and backend-owned media. A different legacy rule set needs a separate review. No API or credentials are inferred from the destination; if needed, specify only the service credential environment variable name. The history field does not enable Responses. See [effort and sampling semantics](effort-compatibility.md#standalone-kimi-k3-chat).

**Optional plain source grants.** Add `--plain-source-review /private/staging/plain-source-review.json` to the same command only for separately approved new sources. See the [standalone synthetic review](../configs/plain-source-review.example.json). Each entry needs an evidence reference, `plain_source_compat: true`, `listeners: ["plain"]`, one direct TCP peer (`/32` or `/128`), nonempty exact path and canonical model lists, and positive `max_concurrency` and `max_pending`. Use separate names and addresses for production and test. Evidence stays in the review file; neither `key_sha256` nor `allow_keyless_src` is accepted or emitted for these grants. The gateway assigns each request its own scope.

The generator reserves all old caller names, including held callers. A new source cannot overlap any old plain policy or another grant. For a held plain caller its original source inventory is required to prove disjointness; if it is unknown, generate without this option until it is reviewed. A TLS-only policy may use the same address under a different name and keeps its existing authentication. Omitting the option leaves the legacy review and output unchanged.

On any validation error, the command exits nonzero without writing a candidate. An existing output directory is refused. Keep unverified callers/production traffic on the existing service. A successful run with held entries is a **partial candidate**; the printed held count and private manifest identify that gap.

Run the isolated tests from the checkout:

    cargo build --locked --offline --bin tokmo-gateway
    RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" python3 -m pytest -q tests/test_ingress_candidate.py tests/test_prepare_plain_source_review.py

The tests run the current Rust gateway against synthetic loopback origins. They check HTTP and TLS dispatch, caller/source/listener/path/model permissions, caller-specific cache salts, and the forwarded K3 Chat JSON. The registry checks cover rejected or overlapping grants. See [unified ingress cutover](unified-ingress.md) for deployment checks.
