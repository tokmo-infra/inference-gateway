"""Execute pinned production worker KEY functions locally, without importing the engine or CUDA."""
import ast
import hashlib
from array import array
from pathlib import Path
from types import SimpleNamespace


def load_key(root, model):
    if model == 'glm-5.3':
        file, pin = 'radix_cache.py', '9423d03abaf5918aa2de7f49dd1c4e2575d943fa555817bd67f8baa0a1b57ede'
        names = {'RadixKey'}
    else:
        assert model == 'glm-5.3-flash'
        file, pin = 'kv_cache_utils.py', 'ec512ea68a5f20352a61f9027b4bba1e1fd98487ae3bf00e3b67189ea87a2c8d'
        names = {'generate_block_hash_extra_keys', '_gen_mm_extra_hash_keys', '_gen_lora_extra_hash_keys',
                 '_gen_prompt_embeds_extra_hash_keys', 'hash_block_tokens'}
    path = Path(root)/file
    code = path.read_bytes()
    assert hashlib.sha256(code).hexdigest() == pin, f'changed origin implementation: {file}'
    tree = ast.parse(code)
    tree.body = [node for node in tree.body if getattr(node, 'name', None) in names]
    assert {node.name for node in tree.body} == names
    # Only text, no LoRA/media/embeddings. Substitute a deterministic hash function
    # and genesis value for vLLM's process-initialized ones; test equivalence, not hash bytes.
    ns = {'array': array, 'BlockHash': bytes, 'NONE_HASH': b'genesis'}
    exec(compile('from __future__ import annotations\n'+ast.unparse(tree),file,'exec'), ns)
    if model == 'glm-5.3':
        return lambda ids, salt: ns['RadixKey'](array('q',ids), cache_salt=salt).child_key(len(ids))
    def block(ids, salt):
        req = SimpleNamespace(cache_salt=salt, mm_features=[], lora_request=None, prompt_embeds=None)
        parent = None
        for i in range(0, len(ids) - 63, 64):
            extras,_ = ns['generate_block_hash_extra_keys'](req, i, i+64, 0)
            parent = ns['hash_block_tokens'](lambda v: hashlib.sha256(repr(v).encode()).digest(), parent, ids[i:i+64], extras)
        assert parent is not None
        return parent
    return block
