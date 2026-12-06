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

For K3, the review identifies the original endpoint(s), route source, namespace, version, profile and supported APIs/history mode. The tool emits a separate `kimi-k3` binding with the same model ID, target `legacy`, generic model handling and backend-owned media. It does not substitute `kimi-k3.1-pro`, clone another profile, or infer credentials or endpoint support. If the backend needs a service credential, specify only its environment variable name in `upstream_api_key_env`. Resolve it privately on the isolated test process. A new profile label is scope metadata; it does **not** implement the old Python parameter rewrites or prove their equivalence.

On any validation error, the command exits nonzero without writing a candidate. An existing output directory is refused. Keep unverified callers/production traffic on the existing service. A successful run with held entries is a **partial candidate**; the printed held count and private manifest identify that gap.

Run the isolated tests from the checkout:

    cargo build --locked --offline --bin tokmo-gateway
    RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" python3 -m pytest -q tests/test_ingress_candidate.py

The wire test uses temporary files, synthetic credentials, a temporary certificate (requires `openssl`), loopback ports, and separate K3 and Pro mock servers. Without the binary, pytest skips the wire test. It verifies actual dispatch, the upstream model field, caller/source/listener/path/model denials, and caller-specific cache salts. It cannot establish which production peer owns a CIDR, which engine is behind a DNS name, engine support for cache isolation, native history continuity, or parity of K3 sampling/tools/media/streaming. Before selecting a real candidate, obtain the owner-approved caller matrix and K3 destination/profile evidence, then verify that node's config and wire behavior against the real original backend in an isolated acceptance run. See [unified ingress cutover](unified-ingress.md) for the separate operational gates.
