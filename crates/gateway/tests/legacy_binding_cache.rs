use http::{HeaderMap, HeaderValue};
use serde_json::json;
use tokmo_gateway::{
    backends::{self, BindingScope, LegacyBindingCache},
    config::{Binding, Target},
    media::Adapter,
    protocol::Api,
};

const DS: &str = "deepseek-v4.1-flash-1017";
const K31: &str = "kimi-k3.1-pro";
// Frozen independently from the old shim-binding/v1 JSON-tuple HMAC, synthetic key only.
const OLD_SALT: &str = "v1.1b0ac983d84dcaa52deb325ad0362786836f7ab69bab26ea2d61036204ea8c2e";
const OLD_SUBSALT: &str = "v1.05f5a2eb2a97224dc07ce68f08d9cc9842aaa97fad8c99b65eebaf4ad510153a";
const OLD_SESSION: &str = "v1.628f2ef66e95c8688f435c929209091e6a5a6f1f0df35b7c1b710e0e4f11bebf";

fn binding(target: &str) -> Binding {
    serde_json::from_value(json!({"target":target,"profile":"official-first-v1","namespace":"ns","version":"1","endpoints":["chat/completions"],"session_affinity_header":"X-Session-ID"})).unwrap()
}

#[test]
fn only_reviewed_models_and_targets_are_eligible() {
    for (name, allowed) in [
        (DS, Target::Dynamo),
        ("deepseek-v4.1-flash-1214", Target::Dynamo),
        (K31, Target::Router),
        ("glm-5.3-flash", Target::Legacy),
    ] {
        for target in [Target::Dynamo, Target::Router, Target::Legacy] {
            assert_eq!(
                LegacyBindingCache::supports(name, target),
                target == allowed
            );
        }
    }
    for retired in ["kimi-k3", "glm-5.3"] {
        assert!(!LegacyBindingCache::supports(retired, Target::Router));
        assert!(!LegacyBindingCache::supports(retired, Target::Legacy));
    }
    assert!(LegacyBindingCache::new("  ".into(), vec![1; 32]).is_err());
    assert!(LegacyBindingCache::new("old".into(), vec![1; 31]).is_err());
}

#[test]
fn old_dynamo_route_with_new_request_ownership() {
    let cache = LegacyBindingCache::new("old".into(), vec![b'o'; 32]).unwrap();
    let mut binding = binding("dynamo-contract");
    let active = BindingScope::new("new-request", &[b'n'; 32]);
    let split = BindingScope {
        legacy_cache: Some(&cache),
        ..active
    };
    let mut h = HeaderMap::new();
    h.insert("x-session-id", HeaderValue::from_static("logical"));
    h.insert("x-dynamo-session-id", HeaderValue::from_static("untrusted"));
    let route = |b: &Binding, s, headers: &HeaderMap| {
        backends::bind_scoped(b, DS, s, "request", headers).unwrap()
    };
    let new = route(&binding, active, &h);
    let compat = route(&binding, split, &h);
    assert_eq!(compat.headers["x-tenant-id"], OLD_SALT);
    assert_eq!(compat.headers["x-dynamo-session-id"], OLD_SESSION);
    assert_eq!(compat.session.as_deref(), Some(OLD_SESSION));
    assert_eq!(compat.scope, new.scope);
    assert_ne!(new.headers["x-tenant-id"], OLD_SALT);
    assert_ne!(
        route(
            &binding,
            BindingScope {
                tenant: "next-request",
                ..split
            },
            &h
        )
        .scope,
        compat.scope
    );
    for headers in [HeaderMap::new(), {
        let mut h = h.clone();
        h.insert("connection", HeaderValue::from_static("X-Session-ID"));
        h
    }] {
        let b = route(&binding, split, &headers);
        assert!(b.session.is_none() && !b.headers.contains_key("x-dynamo-session-id"));
    }
    binding.session_affinity_header = Some("thread-id".into());
    h.insert("thread-id", HeaderValue::from_static("logical"));
    assert!(route(&binding, split, &h).session.is_none()); // Not forwarded by the legacy HTTP edge.
}

#[test]
fn dynamo_prefix_policy_changes_only_the_prefix_header() {
    let mut b = binding("dynamo-contract");
    b.measured_usage = true;
    b.responses_history = Some("shim".into());
    b.validate(DS).unwrap();
    let scope = BindingScope {
        deployment_cache_tenant: Some("old"),
        ..BindingScope::new("caller-a", &[b'o'; 32])
    };
    let mut h = HeaderMap::new();
    h.insert("x-session-id", HeaderValue::from_static("logical"));
    let route = |b: &Binding, s| backends::bind_scoped(b, DS, s, "request", &h).unwrap();
    let shared = route(&b, scope);
    assert_eq!(shared.headers["x-tenant-id"], OLD_SALT); // Existing fixed-deployment wire bytes.
    let private = route(&b, BindingScope::new(scope.tenant, scope.key));
    assert_ne!(private.headers["x-tenant-id"], OLD_SALT);
    assert_eq!(shared.session, private.session);
    assert_eq!(shared.scope, private.scope);

    // Native history may use the same header; never widen such a binding.
    b.responses_history = None; // defaults to backend for this model
    b.validate(DS).unwrap();
    assert_eq!(route(&b, scope).headers, private.headers);
    b.responses_history = Some("shim".into());
    let legacy = LegacyBindingCache::new("old".into(), vec![b'o'; 32]).unwrap();
    let split = BindingScope {
        legacy_cache: Some(&legacy),
        deployment_cache_tenant: Some("different"),
        ..scope
    };
    let old = route(&b, split);
    assert_eq!(old.headers["x-tenant-id"], OLD_SALT);
    assert_eq!(old.session.as_deref(), Some(OLD_SESSION));
    b.isolate_prefix_cache_per_caller = true;
    for (s, session) in [(scope, &private.session), (split, &old.session)] {
        let bound = route(&b, s);
        assert_eq!(bound.headers["x-tenant-id"], private.headers["x-tenant-id"]);
        assert_eq!(bound.scope, private.scope);
        assert_eq!(&bound.session, session);
    }
    for target in [Target::Legacy, Target::Router] {
        b.target = target;
        b.measured_usage = false;
        b.session_affinity_header = None;
        b.router_media_disabled = true;
        b.isolate_prefix_cache_per_caller = false;
        b.validate(DS).unwrap();
        b.isolate_prefix_cache_per_caller = true;
        assert!(b.validate(DS).unwrap_err().contains("isolate_prefix_cache_per_caller"));
    }
}

#[tokio::test]
async fn router_cache_uses_old_key_and_preserves_client_subpartition() {
    let cache = LegacyBindingCache::new("old".into(), vec![b'o'; 32]).unwrap();
    let b = binding("router-contract");
    let media = Adapter::new(false, false, "", false).unwrap();
    for (salt, want) in [(None, OLD_SALT), (Some("chosen"), OLD_SUBSALT)] {
        let mut body = json!({"model":K31,"messages":[{"role":"user","content":"complete"}]});
        if let Some(value) = salt {
            body["cache_salt"] = json!(value);
        }
        let scope = BindingScope {
            legacy_cache: Some(&cache),
            ..BindingScope::new("new-request", &[b'n'; 32])
        };
        backends::prepare::request_scoped(
            &mut body,
            K31,
            Api::Chat,
            &b,
            scope,
            &media,
            false,
            &mut tokmo_gateway::transport::budget::Budget::new(1024 * 1024).reservation(),
        )
        .await
        .unwrap();
        assert_eq!(body["cache_salt"], want);
    }
}
