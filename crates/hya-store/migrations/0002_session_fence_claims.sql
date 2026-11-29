-- Session fences moved out of the `hya/multi-agent` claim namespace into the
-- host's `hya/session-fence` namespace (hya_proto::SESSION_FENCE_CLAIMS).
UPDATE bundle_claim SET bundle = 'hya/session-fence' WHERE bundle = 'hya/multi-agent';
