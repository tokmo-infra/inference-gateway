"""Exercise only synthetic old inventories, approvals and optional loopback binaries."""
from contextlib import ExitStack
import json
import os
import subprocess

import pytest

from test_ingress_candidate import (CHAT, K3, PRO, ROOT, candidate_ingress, fixture, generated,
                                    request, run_cli, upstream)


OPTION = "plain-source-review"
EXAMPLE = ROOT / "configs/plain-source-review.example.json"
PROD, TEST = "fixture-prod-source", "fixture-test-source"


def inputs():
    data = fixture()
    data["old-callers"]["callers"]["unresolved"] = {"src_cidrs": ["192.0.2.64/26"]}
    data[OPTION] = json.loads(EXAMPLE.read_text())
    return data


def blocked(tmp_path, data, reason):
    result = run_cli(tmp_path, data)
    assert result.returncode and "candidate blocked:" in result.stderr and reason in result.stderr, result.stderr
    assert not (tmp_path / "candidate").exists()


def test_only_reviewed_rows_added(tmp_path):
    data = inputs()
    baseline = tmp_path / "baseline"
    baseline.mkdir()
    rules, policy = generated(baseline, {k: v for k, v in data.items() if k != OPTION})
    result = run_cli(tmp_path, data)
    assert result.returncode == 0 and "4 callers, 1 held" in result.stdout, result.stderr
    for name, row in data[OPTION]["callers"].items():
        policy["callers"][name] = {k: v for k, v in row.items() if k != "evidence"}
        assert not {"key_sha256", "allow_keyless_src"} & row.keys()
    assert json.loads((tmp_path / "candidate/callers.json").read_text()) == policy
    assert json.loads((tmp_path / "candidate/rules.json").read_text()) == rules


@pytest.mark.parametrize("field,value,reason", [
    ("listeners", None, "plain-only"), ("listeners", ["plain", "tls"], "plain-only"),
    ("plain_source_compat", None, "plain-only"), ("plain_source_compat", 1, "plain-only"),
    ("key_sha256", [], "unexpected field"), ("allow_keyless_src", True, "unexpected field"),
    ("allow_keyless_src", False, "unexpected field"), ("deepseek_large_media", True, "unexpected field"),
    ("evidence", " ", "missing review evidence"), ("src_cidrs", ["192.0.2.0/24"], "single unicast"),
    ("src_cidrs", ["2001:db8::/64"], "single unicast"), ("src_cidrs", ["192.0.2.41"], "CIDR prefix"),
    ("src_cidrs", ["192.0.2.41/32", "192.0.2.42/32"], "exactly one"),
    ("src_cidrs", ["::ffff:192.0.2.41/128"], "single unicast"),
    ("src_cidrs", ["255.255.255.255/32"], "single unicast"), ("src_cidrs", ["ff02::1/128"], "single unicast"),
    ("src_cidrs", ["::/128"], "single unicast"), ("paths", None, "paths"), ("paths", ["*"], "unsupported path"),
    ("models", [], "explicit nonempty"), ("models", ["deepseek-4.1-flash"], "bound canonical"),
    ("max_concurrency", 0, "positive"), ("max_pending", None, "positive"),
    ("max_concurrency", True, "invalid max_concurrency"),
])
def test_invalid_grant(tmp_path, field, value, reason):
    data = inputs()
    grant = data[OPTION]["callers"][PROD]
    if value is None:
        del grant[field]
    else:
        grant[field] = value
    blocked(tmp_path, data, reason)


@pytest.mark.parametrize("other", ["existing-tls", "old-plain", "unresolved", "EXISTING-TLS", TEST.upper()])
def test_name_is_reserved_even_when_held(tmp_path, other):
    data = inputs()
    grants = data[OPTION]["callers"]
    grants[other] = grants.pop(PROD)
    blocked(tmp_path, data, "caller name already reserved")


@pytest.mark.parametrize("cidr", ["127.0.0.1/32", "192.0.2.65/32", "2001:0db8::42/128"])
def test_reject_source_overlap_with_active_held_and_new(tmp_path, cidr):
    data = inputs()
    data[OPTION]["callers"][PROD]["src_cidrs"] = [cidr]
    blocked(tmp_path, data, "overlapping plain source")


def test_indeterminate_held_plain_source_blocks_only_opt_in(tmp_path):
    data = inputs()
    data["old-callers"]["callers"]["unresolved"] = {}
    blocked(tmp_path, data, "held plain sources needed")
    del data[OPTION]
    generated(tmp_path, data)


def test_review_cannot_convert_old_authentication(tmp_path):
    data = inputs()
    data["review"]["callers"]["old-plain"]["complete"]["plain_source_compat"] = True
    blocked(tmp_path, data, "unexpected field")


@pytest.mark.skipif(not os.getenv("RUST_SHIM_BINARY"), reason="requires local Rust gateway")
def test_generated_source_and_old_tls_share_peer_only(tmp_path):
    data = inputs()
    # The old TLS-only channel legitimately shares the IPv4 peer. No old plain policy does.
    data["review"]["callers"]["old-plain"]["complete"]["src_cidrs"] = ["192.0.2.10/32"]
    data[OPTION]["callers"][PROD]["src_cidrs"] = ["127.0.0.1/32"]
    with ExitStack() as stack:
        url, calls = upstream(stack)
        pro_url, pro_calls = upstream(stack)
        data["review"][K3]["destination"] = data["legacy-rules"]["model_routes"][K3] = url
        for m in data["base-rules"]["model_routes"]:
            data["base-rules"]["model_routes"][m] = pro_url
        result = run_cli(tmp_path, data)
        assert result.returncode == 0, result.stderr
        plain, tls, trust = stack.enter_context(candidate_ingress(tmp_path))
        body = {"model": K3, "messages": [{"role": "user", "content": "fixture"}]}
        for _ in range(2):
            assert request(plain, CHAT, body=body)[0] == 200
        assert len(calls) == 2 and calls[0][1]["cache_salt"] != calls[1][1]["cache_salt"]
        assert request(plain, CHAT, "fixture-tls", body)[0] == 401
        assert request(plain, CHAT, body={**body, "model": PRO})[0] == 404
        assert request(tls, CHAT, body=body, tls=trust)[0] == 401
        assert request(tls, CHAT, "fixture-tls", body, tls=trust)[0] == 404
        assert request(tls, CHAT, "fixture-tls", {**body, "model": PRO}, tls=trust)[0] == 200
        assert len(calls) == 2 and len(pro_calls) == 1


@pytest.mark.skipif(not os.getenv("OLD_RUST_SHIM_BINARY"), reason="requires pre-compat unified gateway")
def test_rollback_binary_rejects_generated_policy(tmp_path):
    assert run_cli(tmp_path, inputs()).returncode == 0
    key = tmp_path / "fixture-key"
    key.write_bytes(b"x" * 32)
    candidate = tmp_path / "candidate"
    result = subprocess.run([os.environ["OLD_RUST_SHIM_BINARY"]], capture_output=True, text=True, timeout=5,
                            cwd=tmp_path, env={"SHIM_HOST": "127.0.0.1", "SHIM_REQUIRE_UNIFIED_INGRESS": "1",
                            "SHIM_RULES_PATH": str(candidate / "rules.json"), "SHIM_BINDING_TENANT": "fixture",
                            "SHIM_BINDING_KEY_FILE": str(key), "SHIM_INGRESS_CALLERS_PATH": str(candidate / "callers.json")})
    assert result.returncode > 0 and "invalid caller policy" in result.stderr


def test_history_channel_grants_are_explicit_and_disjoint(tmp_path):
    data = inputs()
    grant = data[OPTION]['callers'][TEST]
    grant['wg_history_channels'] = {'alpha': ['a' * 64], 'beta': ['b' * 64]}
    result = run_cli(tmp_path, data)
    assert result.returncode == 0, result.stderr
    policy = json.loads((tmp_path/'candidate/callers.json').read_text())
    assert policy['callers'][TEST]['wg_history_channels'] == grant['wg_history_channels']
    grant['wg_history_channels']['beta'] = ['a' * 64]
    directory = tmp_path/'reused'; directory.mkdir()
    blocked(directory, data, 'duplicate WG history credential')


def shared_inputs():
    data = inputs()
    data[OPTION] = json.loads((ROOT/'configs/wg-history-shared-source-review.example.json').read_text())
    return data, data[OPTION]['wg_history_shared_channels']['example-channel-a']


def test_shared_history_review_output(tmp_path):
    data, grant = shared_inputs()
    result = run_cli(tmp_path, data)
    assert result.returncode == 0, result.stderr
    policy = json.loads((tmp_path/'candidate/callers.json').read_text())
    assert policy['wg_history_shared_channels'] == {
        'example-channel-a': {k: grant[k] for k in ('sources', 'bearer_sha256')}}
    assert set(policy['callers']) == {'old-plain', 'existing-tls', 'example-tunnel-a', 'example-tunnel-b'}


@pytest.mark.parametrize('fault,reason', [
    ('one', 'two distinct'), ('three', 'two distinct'), ('unreviewed', 'two distinct'),
    ('same', 'duplicate entry'), ('path', 'two distinct'), ('evidence', 'missing review evidence'),
    ('held', 'duplicate WG history credential'), ('local', 'duplicate WG history credential'),
    ('caller', 'duplicate WG history credential'), ('other', 'duplicate WG history credential'),
])
def test_shared_history_review_refuses_ambiguous_grants(tmp_path, fault, reason):
    data, grant = shared_inputs()
    sources = grant['sources']
    rows = data[OPTION]['callers']
    if fault == 'one': sources.pop()
    elif fault == 'three': sources.append('192.0.2.47')
    elif fault == 'unreviewed': sources[0] = '192.0.2.47'
    elif fault == 'same': sources[1] = sources[0]
    elif fault == 'evidence': del grant['evidence']
    elif fault == 'path': rows['example-tunnel-b']['paths'] = [CHAT]
    elif fault == 'held': data['old-callers']['callers']['unresolved']['key_sha256'] = grant['bearer_sha256']
    elif fault == 'caller': grant['bearer_sha256'] = data['old-callers']['callers']['existing-tls']['key_sha256']
    elif fault == 'local': rows['example-tunnel-a']['wg_history_channels'] = {'example': grant['bearer_sha256']}
    elif fault == 'other': data[OPTION]['wg_history_shared_channels']['another-channel'] = grant
    blocked(tmp_path, data, reason)
