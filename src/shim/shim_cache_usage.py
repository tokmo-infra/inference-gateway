"""Kimi Chat compatibility fields backed by measured Router cache-write headers."""


def cache_writes_from_headers(headers):
    counts = []
    for name in ('msh-usage-cache-write-tokens-5m', 'msh-usage-cache-write-tokens-1h'):
        values = headers.getall(name, []) if hasattr(headers, 'getall') else [headers.get(name)]
        if len(values) != 1 or not isinstance(values[0], str):
            return None
        value = values[0]
        if not value or not value.isascii() or not value.isdecimal() or len(value) > 20:
            return None
        counts.append(int(value))
    return tuple(counts) if sum(counts) <= 2**64 - 1 else None


def project_chat_cache_writes(value, writes):
    if writes is None or not isinstance(value, dict) or 'error' in value or value.get('object') == 'error':
        return
    usage = value.get('usage')
    if not isinstance(usage, dict):
        return
    details = usage.get('prompt_tokens_details')
    measured = details.get('cache_write_tokens') if isinstance(details, dict) else None
    if type(measured) is not int or measured != sum(writes):
        return
    usage['cache_creation'] = dict(ephemeral_5m_input_tokens=writes[0], ephemeral_1h_input_tokens=writes[1])
    usage['claude_cache_creation_5_m_tokens'], usage['claude_cache_creation_1_h_tokens'] = writes
