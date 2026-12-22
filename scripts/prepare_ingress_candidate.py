#!/usr/bin/env python3
"""Prepare private ingress candidate files offline. Never install or reload them."""
import argparse
import ipaddress
import json
import os
from pathlib import Path
import re
from urllib.parse import urlsplit


ENDPOINTS = {"chat/completions", "responses", "messages", "messages/count_tokens"}
CONVERSATION_PATHS = {"/v1/conversations", "/v1/conversations/{id}"}
PATHS = {"/v1/models"} | {"/v1/" + e for e in ENDPOINTS} | CONVERSATION_PATHS
SCOPE = {"key_sha256", "src_cidrs", "allow_keyless_src", "paths", "models"}
COUNTS = {"max_concurrency", "max_pending", "max_queue"}
FLAGS = {"allow_keyless_src", "deepseek_large_media", "force_include_usage"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def obj(value, label, fields=None):
    require(isinstance(value, dict), f"{label}: expected object")
    if fields is not None:
        require(value.keys() <= fields, f"{label}: unexpected field (review privately)")
    return value


def strings(value, label, *, empty=False):
    require(isinstance(value, list) and (empty or value) and
            all(isinstance(s, str) and s and s == s.strip() for s in value),
            f"{label}: expected explicit string list")
    require(len(value) == len(set(value)), f"{label}: duplicate entry")
    return value


def evidence(review, label):
    ref = review.get("evidence")
    require(isinstance(ref, str) and ref.strip(), f"{label}: missing review evidence")


def read(path):
    def unique(pairs):
        result = {}
        for key, value in pairs:
            require(key not in result, "duplicate JSON key")
            result[key] = value
        return result

    def invalid(_):
        raise ValueError("invalid JSON number")

    with path.open(encoding="utf-8") as stream:
        return obj(json.load(stream, object_pairs_hook=unique, parse_constant=invalid), "document")


def model_map(value, label):
    mapping = obj(value, label)
    require(len({k.lower() for k in mapping}) == len(mapping), f"{label}: ambiguous case variants")
    return mapping


def destinations(route):
    urls = strings(route if isinstance(route, list) else [route], "legacy destination")
    identities = set()
    for url in urls:
        try:
            u = urlsplit(url)
            valid = (u.scheme in {"http", "https"} and u.hostname and u.username is None and
                     u.port != 0 and not any(ch in url for ch in "?#\\") and
                     all(ord(ch) > 32 for ch in url))
        except ValueError:
            valid = False
        require(valid, "invalid legacy destination")
        # The gateway strips trailing slashes before appending the API path.
        identities.add((u.scheme, u.hostname, u.port or (443 if u.scheme == "https" else 80), u.path.rstrip("/")))
    return identities


def prepare_rules(base):
    routes = model_map(base.get("model_routes"), "base routes")
    bindings = model_map(base.get("backend_bindings"), "base bindings")
    require(routes and routes.keys() == bindings.keys(), "base routes require matching reviewed bindings")
    for name, route in routes.items():
        obj(bindings[name], "base binding")
        destinations(route)
    for alias, target in model_map(base.get("model_alias", {}), "model_alias").items():
        require(isinstance(target, str) and target in bindings, "unbound alias target")
        require(not any(alias.lower() == m.lower() and target != m for m in bindings),
                "alias shadows a bound model")
    return base


def source_network(cidr, name):
    try:
        net = ipaddress.ip_network(cidr, strict=True)
    except ValueError:
        raise ValueError(f"{name}: invalid source CIDR") from None
    require("/" in cidr and "%" not in cidr and cidr.split("/")[-1].isdigit(), f"{name}: expected CIDR prefix length")
    return net


def check_acl_and_limits(row, name, rules, aliases):
    paths = strings(row.get("paths"), f"{name}: paths", empty=True)
    models = strings(row.get("models"), f"{name}: models", empty=True)
    require(set(paths) <= PATHS, f"{name}: unsupported path")
    if CONVERSATION_PATHS.intersection(paths):
        require(CONVERSATION_PATHS | {"/v1/responses"} <= set(paths)
                and row.get("listeners") == ["tls"] and row.get("key_sha256")
                and not row.get("allow_keyless_src") and not row.get("plain_source_compat")
                and models and all(rules["backend_bindings"].get(m, {}).get("responses_history") == "shim"
                               for m in models), f"{name}: Conversations requires dedicated keyed TLS and Shim history")
    require(all(m in rules["backend_bindings"] and aliases.get(m.lower(), m) == m for m in models),
            f"{name}: model ACL must use bound canonical names")
    for field in FLAGS & row.keys():
        require(type(row[field]) is bool, f"{name}: invalid {field}")
    for field in (COUNTS | {"max_body_bytes"}) & row.keys():
        body_mib = 256 if row.get("plain_source_compat") is True else 192
        limit = (body_mib << 20) if field == "max_body_bytes" else 1_000_000
        require(type(row[field]) is int and 0 <= row[field] <= limit, f"{name}: invalid {field}")
    wait = row.get("max_wait_s", 0)
    require(type(wait) in (int, float) and 0 <= wait <= 3600, f"{name}: invalid max_wait_s")


def check_history_credentials(channel, hashes, digests):
    require(re.fullmatch(r"[A-Za-z0-9._-]{1,64}", channel), "invalid WG history channel")
    for digest in strings(hashes, "WG history credential hashes"):
        require(re.fullmatch(r"[0-9a-fA-F]{64}", digest) and digest.lower() not in digests,
                "invalid or duplicate WG history credential hash")
        digests.add(digest.lower())


def add_plain_sources(document, old, result, rules, aliases, sources, digests):
    obj(document, "plain source review", {"callers", "wg_history_shared_channels"})
    grants = obj(document.get("callers"), "reviewed sources")
    require(grants, "plain source review has no grants")
    reserved = {name.lower() for name in old}
    occupied = [net for _, net, listeners, _ in sources if "plain" in listeners]
    # Hold removes a caller from the output, not its name or its source from the inventory.
    for name in old.keys() - result.keys():
        row = old[name]
        listeners = strings(row.get("listeners", ["plain"]), f"{name}: held listeners")
        require(set(listeners) <= {"plain", "tls"}, f"{name}: unknown held listener")
        if "plain" in listeners:
            for cidr in strings(row.get("src_cidrs"), f"{name}: held plain sources needed to exclude overlap"):
                occupied.append(source_network(cidr, name))

    allowed = {"evidence", "plain_source_compat", "listeners", "src_cidrs", "paths", "models",
               "max_wait_s", "max_body_bytes", "wg_history_channels", "wg_python_history_compat"} | COUNTS
    response_sources = set()
    for name, grant in grants.items():
        require(re.fullmatch(r"[A-Za-z0-9._-]{1,64}", name), "invalid plain source caller ID")
        require(name.lower() not in reserved, f"{name}: caller name already reserved")
        row = dict(obj(grant, name, allowed))
        evidence(row, name)
        del row["evidence"]
        require(row.get("plain_source_compat") is True and row.get("listeners") == ["plain"],
                f"{name}: explicit plain-only compatibility policy required")
        cidrs = strings(row.get("src_cidrs"), f"{name}: src_cidrs")
        require(len(cidrs) == 1, f"{name}: exactly one source required")
        net = source_network(cidrs[0], name)
        ip = net.network_address
        require(net.prefixlen == net.max_prefixlen and not (ip.is_multicast or ip.is_unspecified)
                and (ip.version == 4 or ip.ipv4_mapped is None) and str(ip) != "255.255.255.255",
                f"{name}: expected a single unicast /32 or /128 source")
        row["src_cidrs"] = [str(net)]
        require(not any(net.overlaps(prev) for prev in occupied), f"{name}: overlapping plain source")
        check_acl_and_limits(row, name, rules, aliases)
        require(row["paths"] and row["models"] and all("*" not in m for m in row["models"]),
                f"{name}: explicit nonempty paths and model names required")
        require(row.get("max_concurrency", 0) > 0 and row.get("max_pending", 0) > 0,
                f"{name}: explicit positive max_concurrency and max_pending required")
        if "wg_python_history_compat" in row:
            require(type(row["wg_python_history_compat"]) is bool, "expected boolean WG Python history compatibility")
            if row["wg_python_history_compat"]:
                require("/v1/responses" in row["paths"] and not row.get("wg_history_channels"), "ambiguous WG history policy")
        if "wg_history_channels" in row:
            channels = obj(row["wg_history_channels"], "WG history channels")
            require(channels and "/v1/responses" in row["paths"], "WG history requires channels and Responses access")
            for channel, hashes in channels.items():
                check_history_credentials(channel, hashes, digests)
        if "/v1/responses" in row["paths"]:
            response_sources.add(ip)
        result[name] = row
        reserved.add(name.lower())
        occupied.append(net)

    shared = {}
    for channel, grant in obj(document.get("wg_history_shared_channels", {}), "shared WG channels").items():
        obj(grant, "shared WG channel", {"evidence", "sources", "bearer_sha256"})
        evidence(grant, "shared WG channel")
        peers = [ipaddress.ip_address(s) for s in strings(grant.get("sources"), "shared WG sources")]
        require(len(peers) == 2 and len(set(peers)) == 2 and set(peers) <= response_sources,
                "shared WG history requires two distinct reviewed Responses sources")
        hashes = grant.get("bearer_sha256")
        check_history_credentials(channel, hashes, digests)
        shared[channel] = {"sources": [str(p) for p in peers], "bearer_sha256": hashes}
    return shared


def prepare_callers(old, reviews, rules, plain_source_review=None):
    obj(old, "old callers", {"callers", "auth_fail_status"})
    entries = obj(old.get("callers"), "old callers")
    status = old.get("auth_fail_status", 403)
    require(type(status) is int and status in (401, 403), "invalid auth_fail_status")
    require(entries.keys() == obj(reviews, "caller reviews").keys(),
            "each old caller needs exactly one review; no new identities")
    result, digests, sources = {}, set(), []
    # A held credential must not regain access under another name.
    for name, row in entries.items():
        if obj(reviews[name], "caller decision").get("hold") is True:
            held = obj(row, "held caller").get("key_sha256", [])
            digests.update(h.lower() for h in strings(held, "held key_sha256", empty=True))
    aliases = {k.lower(): v for k, v in rules.get("model_alias", {}).items()}
    for name, old_row in entries.items():
        require(re.fullmatch(r"[A-Za-z0-9._-]{1,64}", name), "invalid caller ID")
        decision = obj(reviews[name], name, {"evidence", "hold", "complete"})
        evidence(decision, name)
        if "hold" in decision:
            require(decision["hold"] is True and "complete" not in decision, f"{name}: ambiguous hold")
            continue
        row = dict(obj(old_row, name, SCOPE | COUNTS | FLAGS |
                       {"listeners", "max_wait_s", "max_body_bytes"}))
        listeners = strings(row.get("listeners", ["plain"]), f"{name}: listeners")
        require(set(listeners) <= {"plain", "tls"}, f"{name}: unknown listener")
        row["listeners"] = listeners
        for k, v in obj(decision.get("complete", {}), name, SCOPE).items():
            # Never widen an existing ACL (including an empty deny-all list).
            if k in ("src_cidrs", "key_sha256", "allow_keyless_src"):
                require(listeners == ["plain"], f"{name}: cannot change TLS authentication")
            if k == "allow_keyless_src" and v is True:
                require(not old_row.get("key_sha256"), f"{name}: cannot downgrade keyed authentication")
            require(k not in row or (k in ("src_cidrs", "key_sha256") and row[k] == []),
                    f"{name}: completion would replace existing {k}")
            row[k] = v
        check_acl_and_limits(row, name, rules, aliases)
        hashes = strings(row.get("key_sha256", []), f"{name}: key_sha256", empty=True)
        require(hashes or row.get("allow_keyless_src") is True, f"{name}: no approved authentication")
        for digest in hashes:
            require(re.fullmatch(r"[0-9a-fA-F]{64}", digest) and digest.lower() not in digests,
                    f"{name}: invalid or duplicate credential hash")
            digests.add(digest.lower())
        for cidr in strings(row.get("src_cidrs"), f"{name}: src_cidrs"):
            net = source_network(cidr, name)
            keyless = row.get("allow_keyless_src", False)
            if keyless:
                require(net.prefixlen > 0, f"{name}: unrestricted keyless source")
            for owner, previous, ls, was_keyless in sources:
                if owner != name and (keyless or was_keyless) and set(listeners).intersection(ls):
                    require(not net.overlaps(previous), f"{name}: overlapping keyless sources")
            sources.append((name, net, listeners, keyless))
        result[name] = row
    policy = {"auth_fail_status": status, "callers": result}
    if plain_source_review is not None:
        shared = add_plain_sources(plain_source_review, entries, result, rules, aliases, sources, digests)
        if shared:
            policy["wg_history_shared_channels"] = shared
    require(result, "all callers held; no usable candidate")
    return policy


def prepare(args):
    review = obj(read(args.review), "review", {"callers"})
    rules = prepare_rules(read(args.base_rules))
    source_review = read(args.plain_source_review) if args.plain_source_review is not None else None
    callers = prepare_callers(read(args.old_callers), review.get("callers"), rules, source_review)
    # Refuse even an empty existing directory. Validate both files before writing either.
    args.out_dir.mkdir(mode=0o700)
    created = []
    try:
        for filename, data in (("rules.json", rules), ("callers.json", callers)):
            path = args.out_dir / filename
            with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w", encoding="utf-8") as f:
                created.append(path)
                json.dump(data, f, indent=2, allow_nan=False)
                f.write("\n")
    except BaseException:
        for path in created:
            path.unlink()
        args.out_dir.rmdir()
        raise
    held = sum(d.get("hold") is True for d in review["callers"].values())
    print(f"candidate only: {len(callers['callers'])} callers, {held} held; "
          "rules.json and callers.json prepared")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    for option in ("base-rules", "old-callers", "review", "out-dir"):
        cli.add_argument("--" + option, required=True, type=Path)
    cli.add_argument("--plain-source-review", type=Path, help="separately approved new single-source plain callers")
    try:
        prepare(cli.parse_args())
    except (ValueError, OSError) as e:
        cli.exit(1, f"candidate blocked: {e}\n")
