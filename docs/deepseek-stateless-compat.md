# DeepSeek stateless API compatibility

Set `deepseek_stateless_compat: true` on an operator-selected DeepSeek Dynamo binding. It is off by default. Set `default_thinking_off: false` separately to match the provider's default reasoning mode without overriding explicit choices.

Messages accepts container and skill descriptors without provisioning resources. Client tool declarations and required-tool checks are preserved. Inline plain text documents can request citations: the model receives literal document text, and may cite it in prose. No structured citation is generated. For prior assistant text, char_location offsets are checked against earlier inline documents in Unicode characters before removing citation metadata. CountTokens uses the same input conversion.

For complete inline Responses requests the provider returns synchronous results even if background was requested. Shim forces store and background to false in this case. An id/version prompt hint is ignored with inline input only when no real template registry is configured. No lookup of another tenant's template, task creation, or resume is implied. Configured registries, stored history, encryption and explicit storage continue through existing checks. No cache retention or moderation policy is discarded by this setting.
