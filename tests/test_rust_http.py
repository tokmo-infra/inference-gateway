"""Run the existing backend contract assertions through the actual Rust executable.

Enable with RUST_SHIM_BINARY plus the pinned DYNAMO_SOURCE/VLLM_ROUTER_* fixtures.
The client adapter starts a process; no Python forwarding path is involved.
"""
import asyncio
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile

import aiohttp
import pytest
from shim import shim
import test_dynamo_http as ds
import test_router_http as kimi
import test_http_media as media_tests
import test_deepseek_defaults as defaults
import test_mixed_models_http as mixed
from test_mixed_models_http import mixed_models  # noqa: F401; pytest fixture

test_ds_usage = ds.test_public_usage_and_backend_binding
test_ds_stop = ds.test_messages_reports_engine_matched_stop
test_ds_eof = ds.test_missing_invalid_usage_and_eof_fail_then_recover
test_ds_length = ds.test_length_is_not_reported_as_normal_stop
test_ds_tools = ds.test_tools_schema_and_call_id_survive_http_roundtrip
test_ds_controls = ds.test_thinking_off_and_stop_are_effective_controls
test_ds_mode = ds.test_ds_explicit_mode_wins_over_conflicting_effort
test_ds_cancellation = ds.test_streaming_progress_and_cancellation_reach_dynamo
test_ds_cache = ds.test_known_zero_full_cache_and_late_usage
test_ds_sampling = ds.test_effective_sampling_on_real_frontend
test_ds_reasoning = ds.test_reasoning_and_answer_remain_separate
test_ds_tool_selection = ds.test_tool_selection_reaches_native_frontend
test_kimi_protocols = kimi.test_kimi_three_protocols_official_parameters_and_usage
test_kimi_stop_boundaries = kimi.test_kimi_stop_boundaries
@pytest.mark.parametrize('api,key', [('chat/completions','stop'),('messages','stop_sequences')])
def test_kimi_explicit_backend_stop_capacity(router_http, tmp_path, monkeypatch, api, key):
    kimi.configure(tmp_path, monkeypatch, router_http)
    rules=shim.rules()
    rules['backend_bindings']['kimi-k3.1-pro']['max_stop_sequences']=4
    monkeypatch.setattr(shim,'rules',lambda:rules)
    async def run():
        async with RustClient({}) as client:
            body=kimi.payload(api,False);body[key]=['s1','s2','s3','s4','s5']
            response=await client.post('/v1/'+api,json=body)
            assert response.status==400,await response.text()
            await response.read()
            body[key].pop()
            response=await client.post('/v1/'+api,json=body)
            assert response.status==200,await response.text()
            await response.read()
    asyncio.run(run())
test_kimi_animations = media_tests.test_kimi_animation_uses_bundled_ffmpeg
test_kimi_tools = kimi.test_tools_and_history_preserve_ids_schema_and_arguments
test_kimi_errors = kimi.test_saved_production_errors_keep_semantics_and_recover
test_kimi_prefill_abort = kimi.test_aborted_prefill_never_reaches_decode_and_recovers
test_kimi_catalog = kimi.test_alias_catalog_unknown_model_and_count_endpoint
test_kimi_usage = kimi.test_kimi_chat_stream_usage_visibility
test_kimi_terminals = kimi.test_router_missing_or_invalid_stream_terminal_fails_and_recovers
test_media_images = media_tests.test_inline_images_worker_and_native_wire
test_media_video = media_tests.test_kimi_video_worker_http_and_native_bytes
test_media_prefix_stability = media_tests.test_append_screenshots_keeps_history_identical_after_worker_restart
test_ds_default_controls = defaults.test_effective_default_or_explicit
test_ds_default_invalid = defaults.test_invalid_controls_never_reach_engine
test_ds_ignored_budget = defaults.test_messages_ignores_budget_and_top_k
test_ds_template_alias = defaults.test_template_alias_cannot_bypass_controls
test_mixed_dispatch = mixed.test_mixed_aliases_dispatch_controls_and_cache_scope
test_mixed_history = mixed.test_history_and_count_capabilities_stay_model_specific


class RustClient:
    def __init__(self, spec):
        self.spec = spec

    async def __aenter__(self):
        self.temp = tempfile.TemporaryDirectory(prefix='shim-rust-http-')
        root = Path(self.temp.name)
        rules = shim.rules()
        (root / 'rules.json').write_text(json.dumps(rules))
        (root / 'cluster.key').write_bytes(b'c' * 32)
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        env = {**os.environ, 'SHIM_HOST':'127.0.0.1', 'SHIM_PORT':str(port),
            'SHIM_WORKERS':'4', 'SHIM_RULES_PATH':str(root / 'rules.json'),
            'SHIM_HISTORY_ENABLE':'1', 'SHIM_HISTORY_NODE':'local', 'SHIM_HISTORY_IDENTITY':'bearer',
            'SHIM_HISTORY_DIR':str(root / 'history'), 'SHIM_HISTORY_CLUSTER_KEY_FILE':str(root / 'cluster.key'),
            'SHIM_REQUEST_MEMORY_MIB':str(self.spec.get('request_memory_mib', 2048)), 'SHIM_STREAM_MEMORY_MIB':'256'}
        for name in ('SHIM_PEER_PORT','SHIM_HISTORY_PEER_NODE','SHIM_HISTORY_PEER_URL','SHIM_MEDIA_LINK_BPS'):
            env.pop(name, None)
        self.log = (root / 'server.log').open('w+')
        self.proc = subprocess.Popen([os.environ['RUST_SHIM_BINARY']], env=env, stdout=self.log, stderr=subprocess.STDOUT)
        self.session = aiohttp.ClientSession(base_url=f'http://127.0.0.1:{port}', timeout=aiohttp.ClientTimeout(total=30))
        for _ in range(150):
            if self.proc.poll() is not None:
                self.log.seek(0)
                raise AssertionError(self.log.read())
            try:
                async with self.session.get('/shim_health') as response:
                    assert (await response.json())['runtime'] == 'rust'
                    return self
            except aiohttp.ClientError:
                await asyncio.sleep(.02)
        raise AssertionError('Rust startup deadline')

    async def __aexit__(self, *args):
        await self.session.close()
        self.proc.terminate()
        try:
            await asyncio.wait_for(asyncio.to_thread(self.proc.wait), 5)
        except asyncio.TimeoutError:
            self.proc.kill()
            await asyncio.to_thread(self.proc.wait)
        self.log.close()
        self.temp.cleanup()

    async def post(self, path, **kwargs):
        return await self.session.post(path, **kwargs)

    async def get(self, path, **kwargs):
        return await self.session.get(path, **kwargs)


@pytest.fixture(autouse=True)
def actual_rust(monkeypatch):
    if not os.getenv('RUST_SHIM_BINARY'):
        pytest.skip('set RUST_SHIM_BINARY to the compiled Rust gateway')
    monkeypatch.setattr(shim, 'create_app', lambda **kwargs: kwargs)
    for module in (ds, kimi, media_tests, defaults, mixed):
        monkeypatch.setattr(module, 'TestClient', RustClient)
        monkeypatch.setattr(module, 'TestServer', lambda app, **kwargs: app)


@pytest.mark.parametrize('stream', (False, True))
def test_kimi_stateless_response_metadata(router_http, tmp_path, monkeypatch, stream):
    """Actual Router omits store and defaults tool_choice to none without tools."""
    kimi.configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with RustClient({}) as client:
            reply = await client.post('/v1/responses', json=kimi.payload('responses', stream))
            raw = await reply.text()
            assert reply.status == 200, raw
            values = ([e['response'] for e in ds.events(raw) if 'response' in e]
                      if stream else [json.loads(raw)])
            assert values
            for response in values:
                assert response['tool_choice'] == 'auto'
                assert response['store'] is False
                assert response['background'] is False
                assert response['previous_response_id'] is None
                assert response['conversation'] is None
            terminal = values[-1]
            assert terminal['status'] == 'completed'
            assert terminal['usage']['input_tokens'] > 0
        assert terminal['usage']['input_tokens_details']['cached_tokens'] == 17
    asyncio.run(run())
