"""Bounded, explicitly local Responses history for a single sticky owner.

This is not a shared multi-host store. Enable it only on an isolated binding or
with externally enforced owner affinity; a shared storage implementation remains
a separate release requirement for round-robin gateway replicas.
"""
from collections import OrderedDict
from copy import deepcopy
import json

from .shim_protocol import ProtocolError


class LocalResponseHistory:
    def __init__(self, entries=4096, max_bytes=64 * 1024 * 1024):
        self.entries, self.max_bytes = entries, max_bytes
        self.records = OrderedDict()
        self.size = 0

    def prepare(self, body, scope):
        body = deepcopy(body)
        for field in ("conversation", "previous_input_messages"):
            if body.get(field) is not None:
                raise ProtocolError(field, "This history parameter is not supported by the selected binding.")
        previous = body.pop("previous_response_id", None)
        if previous is not None and (not isinstance(previous, str) or not previous):
            raise ProtocolError("previous_response_id", "Expected a response ID string.")
        if previous is not None:
            key = (scope, previous)
            if key not in self.records:
                error = ProtocolError("previous_response_id", "The previous response was not found.")
                error.status = 404
                raise error
            self.records.move_to_end(key)
            history = json.loads(self.records[key])
            body["input"] = history + self.items(body.get("input"))
        if body.get("store") is not None and type(body["store"]) is not bool:
            raise ProtocolError("store", "Expected a boolean.")
        store = body.get("store", True) is True
        return body, store, previous

    @staticmethod
    def items(value):
        if value is None:
            # Responses can be driven by instructions alone; the native
            # request validator decides whether a request is otherwise valid.
            return []
        if isinstance(value, str):
            return [{"role": "user", "content": value}]
        if isinstance(value, list):
            return deepcopy(value)
        raise ProtocolError("input", "Expected text or input items.")

    def remember(self, scope, request, response):
        if response.get("status") not in ("completed", "incomplete"):
            return
        response_id, output = response.get("id"), response.get("output")
        if not isinstance(response_id, str) or not isinstance(output, list):
            raise ValueError("missing response ID or output")
        raw = json.dumps(self.items(request.get("input")) + output, ensure_ascii=False).encode()
        if len(raw) > self.max_bytes:
            raise ValueError("response history exceeds configured capacity")
        key = (scope, response_id)
        old = self.records.pop(key, b"")
        self.size += len(raw) - len(old)
        self.records[key] = raw
        while len(self.records) > self.entries or self.size > self.max_bytes:
            _, value = self.records.popitem(last=False)
            self.size -= len(value)
