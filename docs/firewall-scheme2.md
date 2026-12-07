# Scheme 2: synthetic firewall regression

The two public fixtures, **alpha** and **beta**, are synthetic examples. They use RFC 5737 IPv4 and RFC 3849 IPv6 documentation addresses, invented interface names, locally administered dummy MACs, and anonymous rules for unrelated traffic. Loopback and wildcard socket binds have their normal meanings. Neither fixture is a host snapshot or a deployment file.

An earlier, separate offline regression used private firewall captures. That run tested the captured policy in isolated namespaces. The public regression uses the same admission and connection-count checks, with invented endpoints and a smaller set of unrelated rules. It does not verify the current configuration of any deployment. The public results contain only outcomes from the **synthetic** run; private inputs and logs are not part of this repository.

| Synthetic ingress | 8080 | 18443 | 18444 |
| --- | --- | --- | --- |
| LAN | Both listed clients | First client only | First client only; stays native |
| Tunnel | Any source on that interface | Deny | Deny |
| WAN | Deny | One IPv4 source to one local VIP; shared limit 12,288 (native legacy path also retains 512) | Deny |
| Other external input | Deny | Deny | Deny |

The IPv4 prerouting rules translate only the port for eligible local destinations: 8080 to 28080, and 18443 to 28443. The input guard checks the interface, source, DNAT status, and original TCP port. For WAN TLS it also checks both the original and current destination against the VIP. Direct external access to either alternate port is denied. IPv6 tunnel HTTP and locally originated traffic keep their native paths. Unrelated permits are left alone.

The limit is per node for the **one eligible WAN source**; it is not a request rate or a separate allowance for each listener. Stage the shared count while the old input rule still sees native attempts. Established connections that predate staging bypass the new count. The example pauses its generator and proves its namespace has zero conntracks before building the mixed population. A live system would need its own proof that the pre-stage cohort, including in-flight arrivals, has drained and no writer has replaced the limiter. A quiet socket list or matching rules text is insufficient. Rollback removes only new-flow NAT; keep the shared limiter and both listeners until translated flows drain.

## Reproducing the example

From the repository root, render inert review text:

    python3 scripts/firewall_scheme2_candidate.py stage --example alpha --baseline tests/fixtures/firewall_scheme2_alpha.nft

The CLI accepts stage, one-test, one-primary, cut, or rollback and prints only comments. For the packet regression use a Linux lab with bash, util-linux, iproute2, nftables and Python 3, running as root or with passwordless sudo for namespace creation:

    bash scripts/firewall_scheme2_lab.sh alpha
    bash scripts/firewall_scheme2_lab.sh beta

An optional second argument selects an SSH lab executor. The runner verifies a fresh network namespace with only loopback, private PID/mount namespaces, and an empty ruleset before extracting the three test inputs into a private tmpfs. There is no host firewall snapshot, service query, public route, or persistent listener. The TCP peers communicate only over isolated veth links. This uses host kernel resources; it is not a VM.

The results in `tests/fixtures/firewall_scheme2_synthetic_results.txt` cover 68 cases in each of four phases per example, five mismatched translations, destination IP/port at the listener, and socket continuity. At 256 native plus 12,032 translated WAN connections, attempt 12,289 must increment the shared drop counter while LAN TLS still connects. After rollback a released translated slot can be filled by a native connection, but the next excess attempt still drops. This tests TCP and netfilter; it does not test TLS handshakes, application behavior, VIP movement or production load.

The two one-connection stages select only the specified tunnel source on a new SYN. Each ticket expires after 45 seconds. Roll back the selection before arming the next source; the already selected connection may continue to carry requests. The example leaves spent ticket sets in place to prevent accidentally rearming the same phase.
