# Forward a public model name to one backend

In the operator's rules.json add a model_forwarding entry. The external name has its own caller model grant; the upstream model must already have a binding. Example entry inside the existing rules (do not replace the other rules):

~~~json
{"model_forwarding":{"model-test-1":{"origin":"http://192.168.17.55:31600","upstream_model":"deepseek-v4.1-flash-1017"}}}
~~~

Add model-test-1 to the intended authenticated caller's models in callers.json if that caller has an explicit model list. For a New API client key enforce the client model grant there as well: the Shim sees the channel credential, not the customer's key. This entry sends only this public name to this origin; other names retain their existing upstream selection. The backend receives the upstream model in the request, and may report that name in its response. Protocol preparation, history and the existing cache policy use the upstream model binding. This is a route name, not an isolation boundary. Use a separate binding when history or cache domains must differ.

The origin is a literal HTTP(S) IP and explicit port, with no path, credentials or query. In primary/standby deployments it must be an approved destination; for an additional internal IP:port use the existing hot_backend_origins approval for the **upstream model** in the same rules snapshot when the topology permits it. No default route is used. Publish atomically to the watched rules file. New requests take one snapshot; invalid updates retain the prior snapshot. To retire a name remove its route before removing any remaining caller grant. For a permanent change update the deployment's source of truth and integrity manifest too: a live reload alone does not update pinned boot manifests. The example does not grant or publish this alias in production.

On a sealed release set SHIM_MODEL_FORWARDING_FILE to a separate persistent operator-owned JSON file, initialized with {"model_forwarding":{}}. It accepts only model_forwarding and optional hot_backend_origins (define approvals in just one file). The same watcher loads and validates both files together, both at startup and on update; its last valid in-memory rules remain in use if either file is invalid. Persist the last valid file for subsequent starts. Keep identical approved changes on both hosts. Use this file instead of modifying immutable release rules or manifests. A reload never changes an existing key's grant.
