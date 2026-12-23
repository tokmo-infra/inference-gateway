//! Per-rule snapshots. Discovery happens once on install, never in the request path.
use crate::transport::App;
use http::HeaderValue;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{Arc, OnceLock},
    time::Duration,
};

pub const HEADER: &str = "x-dynamo-meta-tokmo-prefill-v1";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    hardware: Hardware,
    #[serde(default)]
    pub(crate) kimi_media: bool,
    #[serde(default)]
    pub(crate) ds_media: bool,
    estimate: Option<Estimate>,
    #[serde(default)]
    mode: Mode,
    #[serde(default = "full")]
    enforce_percent: u8,
    unc_tps_per_rank: u32,
    block_size: u32,
    max_wait_s: Option<u32>,
    #[serde(default = "bounds")]
    unc_bounds: [u32; 3],
    #[serde(skip)]
    ready: Arc<OnceLock<Prepared>>,
}


#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Estimate {
    concurrency: u32,
    lookup_concurrency: u32,
    timeout_ms: u32,
}

impl Estimate {
    fn valid(&self) -> bool {
        (1..=1024).contains(&self.concurrency)
            && (1..=64).contains(&self.lookup_concurrency)
            && self.lookup_concurrency <= self.concurrency
            && (100..=2000).contains(&self.timeout_ms)
    }
}

#[derive(Debug)]
struct Prepared {
    shadow: HeaderValue,
    enforce: HeaderValue,
}

fn full() -> u8 {
    100
}

pub fn cohort(key: &[u8], tenant: &str, namespace: &str, session: &str) -> u8 {
    let id = crate::backends::opaque_id(key, "prefill-rollout/v1", &[tenant, namespace, session]);
    (u32::from_str_radix(&id[3..11], 16).expect("opaque id starts with v1. and hex") % 100) as u8
}

/// Estimate only when native rendering cannot finish. Count non-media wire
/// bytes conservatively and reserve a fixed image budget, never base64 tokens.
pub(crate) fn media_budget(body: &Value, api: crate::protocol::Api) -> (usize, usize) {
    let slots = crate::media::slots(body, api);
    let encoded = slots.iter().filter_map(|s| body.pointer(&s.pointer)).map(|part| {
        let image = &part["image_url"];
        image.as_str().or_else(|| image["url"].as_str())
            .or_else(|| part["source"]["data"].as_str())
            .map_or(0, str::len)
    }).sum();
    (encoded, slots.len())
}

#[derive(Clone, Copy)]
pub(crate) enum MediaPolicy {
    Kimi,
    DeepSeek,
}

mod deepseek_image;

pub(crate) enum MediaEstimate {
    Kimi((usize, usize)),
    DeepSeek(usize),
}

impl MediaPolicy {
    pub(crate) fn measure(self, body: &Value, api: crate::protocol::Api) -> MediaEstimate {
        match self {
            Self::Kimi => MediaEstimate::Kimi(media_budget(body, api)),
            Self::DeepSeek => MediaEstimate::DeepSeek(deepseek_image::extra(body, api)),
        }
    }
}

impl MediaEstimate {
    pub(crate) fn header(self, base: &HeaderValue, bytes: usize) -> Option<HeaderValue> {
        match self {
            Self::Kimi(media) => kimi_header(base, bytes, media),
            Self::DeepSeek(extra) => {
                // Dynamo already tokenized the text. Attach only the bounded
                // extra tokens if its native MM layout is unavailable.
                let mut policy: Value = serde_json::from_slice(base.as_bytes()).ok()?;
                policy["ds_media_tokens"] = json!(extra.clamp(1, 1_048_576));
                encode_media(&policy)
            }
        }
    }
}

pub(crate) fn kimi_header(
    base: &HeaderValue,
    bytes: usize,
    (encoded, count): (usize, usize),
) -> Option<HeaderValue> {
    let mut policy: Value = serde_json::from_slice(base.as_bytes()).ok()?;
    let budget = bytes.saturating_sub(encoded)
        .saturating_add(count.max(1).saturating_mul(4096));
    policy["media_unc"] = json!(budget.min(1_048_576));
    if bytes > 8 * 1024 * 1024 {
        // Avoid sending very large images to both render and generation.
        policy["budget_only"] = json!(true);
    }
    encode_media(&policy)
}

fn encode_media(policy: &Value) -> Option<HeaderValue> {
    let bytes = serde_json::to_vec(policy).ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let mut header = HeaderValue::from_bytes(&bytes).ok()?;
    header.set_sensitive(true);
    Some(header)
}

fn bounds() -> [u32; 3] {
    [2048, 8192, 65536]
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Off,
    Shadow,
    Enforce,
}

impl Default for Mode {
    fn default() -> Self {
        Self::Shadow
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
enum Hardware {
    #[serde(alias = "b300")]
    B300,
    #[serde(rename = "6000D", alias = "6000d")]
    Gpu6000D,
}

impl Policy {
    pub(super) fn validate(&self) -> Result<(), String> {
        let [s, m, l] = self.unc_bounds;
        if !(0 < s && s < m && m < l)
            || self.unc_tps_per_rank == 0
            || self.block_size == 0
            || self.max_wait_s == Some(0)
            || self.enforce_percent > 100
            || self.estimate.as_ref().is_some_and(|v| !v.valid())
        {
            return Err(
                "invalid prefill_admission bounds, throughput, block size, wait or percentage"
                    .into(),
            );
        }
        Ok(())
    }

    fn encode(&self, ranks: BTreeSet<String>) -> Option<Prepared> {
        if ranks.is_empty() || matches!(self.mode, Mode::Off) {
            return None;
        }
        let wait = self.max_wait_s.unwrap_or(match self.hardware {
            Hardware::B300 => 60,
            Hardware::Gpu6000D => 180,
        });
        let build = |enforce: bool| {
            let mut value = json!({
                "enforce": enforce, "max_wait_s":wait,
                "unc_bounds":self.unc_bounds, "unc_tps_per_rank":self.unc_tps_per_rank,
                "block_size":self.block_size, "ranks":ranks,
            });
            // An absent estimate must emit precisely the legacy wire schema.
            if let Some(e) = &self.estimate {
                value["estimate"] = json!({
                    "concurrency": e.concurrency,
                    "lookup_concurrency": e.lookup_concurrency,
                    "timeout_ms": e.timeout_ms,
                });
            }
            let value = value.to_string();
            if value.len() > 4096 {
                return None;
            }
            let mut header = HeaderValue::from_str(&value).ok()?;
            header.set_sensitive(true);
            Some(header)
        };
        Some(Prepared {
            shadow: build(false)?,
            enforce: build(true)?,
        })
    }

    /// Non-selected requests still carry the full policy for shadow accounting.
    pub fn header(&self, bucket: impl FnOnce() -> u8) -> Option<HeaderValue> {
        let prepared = self.ready.get()?;
        let enforce = matches!(self.mode, Mode::Enforce)
            && (self.enforce_percent == 100
                || self.enforce_percent > 0 && bucket() < self.enforce_percent);
        Some(
            if enforce {
                &prepared.enforce
            } else {
                &prepared.shadow
            }
            .clone(),
        )
    }
}

fn workers(body: &[u8]) -> Option<BTreeSet<String>> {
    let doc: Value = serde_json::from_slice(body).ok()?;
    let mut ranks = BTreeSet::new();
    for w in doc.get("workers")?.as_array()? {
        if w.get("worker_type")?.as_str()? != "prefill" || !w.get("is_healthy")?.as_bool()? {
            continue;
        }
        let url = w.get("url")?.as_str()?;
        let (instance, dp) = match url.rsplit_once('@') {
            Some((base, n)) => (base, n.parse::<u32>().ok()?),
            None => (url, 0),
        };
        let parsed = url::Url::parse(instance).ok()?;
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || parsed.host_str().is_none()
        {
            return None;
        }
        ranks.insert(format!("{instance}@{dp}"));
    }
    Some(ranks)
}

fn registered(body: &[u8]) -> Option<BTreeSet<String>> {
    let mut ranks = BTreeSet::new();
    for line in std::str::from_utf8(body).ok()?.lines() {
        let Some(row) = line.strip_prefix("dynamo_component_router_worker_registered{") else {
            continue;
        };
        let (labels, value) = row.rsplit_once('}')?;
        if value.split_whitespace().next()?.parse::<f64>().ok()? != 1.0 {
            continue;
        }
        let field = |key: &str| {
            labels.split(',').find_map(|s| {
                let (k, v) = s.trim().split_once('=')?;
                (k == key).then_some(v.trim_matches('"'))
            })
        };
        if field("worker_type")? != "prefill" {
            continue;
        }
        let id = field("router_worker_id")?.parse::<u64>().ok()?;
        let dp = field("dp_rank")?.parse::<u32>().ok()?;
        ranks.insert(format!("{id}@{dp}"));
    }
    Some(ranks)
}

pub async fn discover(client: &reqwest::Client, origin: &str) -> Option<BTreeSet<String>> {
    let base = origin.trim_end_matches('/');
    let mut resp = client.get(format!("{base}/workers")).send().await.ok()?;
    let dynamo = resp.status() == http::StatusCode::NOT_FOUND;
    if dynamo {
        resp = client.get(format!("{base}/metrics")).send().await.ok()?;
    }
    if !resp.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 16 * 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    if dynamo {
        registered(&bytes)
    } else {
        workers(&bytes)
    }
}

pub fn prepare(app: &Arc<App>, rules: &super::Rules) {
    for (model, binding) in &rules.backend_bindings {
        for (origin, policy) in &binding.prefill_admission {
            if matches!(policy.mode, Mode::Off) {
                continue;
            }
            let check = rules.hot_backend_origins.is_some().then(|| app.clone());
            let (client, model, origin, policy) = (
                app.client.clone(),
                model.clone(),
                origin.clone(),
                policy.clone(),
            );
            tokio::spawn(async move {
                if let Some(app) = check
                    && app.verify_selected_origin(&origin).await.is_err()
                {
                    return;
                }
                let result =
                    tokio::time::timeout(Duration::from_secs(3), discover(&client, &origin)).await;
                if let Ok(Some(ranks)) = result {
                    let count = ranks.len();
                    if let Some(header) = policy.encode(ranks) {
                        let _ = policy.ready.set(header);
                        eprintln!(
                            "prefill policy model={model} ranks={count} mode={:?} enforce_percent={}",
                            policy.mode, policy.enforce_percent
                        );
                        return;
                    }
                }
                eprintln!("prefill policy inactive model={model}: inventory unavailable");
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepseek_media_header_is_opt_in_and_never_counts_wire_bytes() {
        let config = json!({"hardware":"B300","unc_tps_per_rank":35329,"block_size":128});
        let policy: Policy = serde_json::from_value(config.clone()).unwrap();
        assert!(!policy.ds_media);
        let mut enabled = config;
        enabled["ds_media"] = json!(true);
        let policy: Policy = serde_json::from_value(enabled).unwrap();
        assert!(policy.ds_media);
        let base = policy.encode(BTreeSet::from(["p@0".into()])).unwrap().enforce;
        for (count, want) in [(0, 1), (183, 183), (366, 366), (usize::MAX, 1_048_576)] {
            let header = MediaEstimate::DeepSeek(count).header(&base, usize::MAX).unwrap();
            assert!(header.is_sensitive());
            let mut v: Value = serde_json::from_slice(header.as_bytes()).unwrap();
            assert_eq!(v.as_object_mut().unwrap().remove("ds_media_tokens"), Some(json!(want)));
            assert_eq!(v, serde_json::from_slice::<Value>(base.as_bytes()).unwrap());
        }
    }

    #[test]
    fn kimi_media_excludes_inline_content_from_text_cost() {
        use crate::protocol::Api;
        let config = json!({"hardware":"B300","unc_tps_per_rank":27154,"block_size":512});
        let policy: Policy = serde_json::from_value(config).unwrap();
        assert!(!policy.kimi_media);
        let base = policy.encode(BTreeSet::from(["p@0".into()])).unwrap().shadow;
        let media = "data:image/png;base64,AAAA";
        for (api, body, bytes) in [
            (Api::Chat, json!({"messages":[{"content":[{"type":"image_url",
                "image_url":{"url":media}}]}]}), media.len()),
            (Api::Messages, json!({"messages":[{"content":[{"type":"tool_result",
                "content":[{"type":"image","source":{"type":"base64","data":"AAAA"}}]}]}]}), 4),
            (Api::Responses, json!({"input":[{"content":[{"type":"input_image",
                "image_url":media}]}]}), media.len()),
        ] {
            let count = media_budget(&body, api);
            assert_eq!(count, (bytes, 1));
            let value = kimi_header(&base, 300 + bytes, count).unwrap();
            let h: Value = serde_json::from_slice(value.as_bytes()).unwrap();
            assert_eq!(h["media_unc"], 4396);
            assert_eq!(h["enforce"], false);
        }
        let h = kimi_header(&base, 12 << 20, (10 << 20, 2)).unwrap();
        assert!(h.is_sensitive());
        let v: Value = serde_json::from_slice(h.as_bytes()).unwrap();
        assert_eq!(v["budget_only"], true);
        assert_eq!(v["media_unc"], 1_048_576);
    }

    #[test]
    fn default_shadow_wait_by_hardware_and_explicit_override() {
        let mut config = json!({"hardware":"B300","unc_tps_per_rank":40000,"block_size":16});
        let encode = |value: &Value| {
            let policy: Policy = serde_json::from_value(value.clone()).unwrap();
            policy.validate().unwrap();
            assert!(policy.header(|| 0).is_none());
            assert!(policy.encode(BTreeSet::new()).is_none());
            let ready = policy.encode(BTreeSet::from(["p@0".to_owned()]))?;
            policy.ready.set(ready).unwrap();
            policy.header(|| 0).map(|h| {
                assert!(h.is_sensitive());
                serde_json::from_slice::<Value>(h.as_bytes()).unwrap()
            })
        };
        let shadow = encode(&config).unwrap();
        assert_eq!(shadow["max_wait_s"], 60);
        assert_eq!(shadow["unc_bounds"], json!([2048, 8192, 65536]));
        assert_eq!(shadow["enforce"], false);
        config["hardware"] = json!("6000D");
        config["mode"] = json!("enforce");
        assert_eq!(encode(&config).unwrap()["max_wait_s"], 180);
        config["max_wait_s"] = json!(45);
        assert_eq!(encode(&config).unwrap()["max_wait_s"], 45);
        assert_eq!(encode(&config).unwrap()["enforce"], true);
        config["mode"] = json!("off");
        assert!(encode(&config).is_none());
    }

    #[test]
    fn rollout_is_sticky_and_other_sessions_still_get_shadow_headers() {
        let value = json!({"hardware":"B300","unc_tps_per_rank":40000,"block_size":16,
                          "mode":"enforce","enforce_percent":10});
        let mut policy: Policy = serde_json::from_value(value).unwrap();
        policy
            .ready
            .set(policy.encode(BTreeSet::from(["p@0".into()])).unwrap())
            .unwrap();
        let header = |p: &Policy, n| {
            serde_json::from_slice::<Value>(p.header(|| n).unwrap().as_bytes()).unwrap()
        };
        assert_eq!(header(&policy, 9)["enforce"], true);
        let mut outside = header(&policy, 10);
        assert_eq!(outside["enforce"], false);
        outside["enforce"] = json!(true);
        assert_eq!(outside, header(&policy, 9));
        let bin = cohort(b"key", "tenant", "ns", "s1");
        assert_eq!(bin, cohort(b"key", "tenant", "ns", "s1"));
        policy.enforce_percent = 0;
        assert_eq!(header(&policy, 0)["enforce"], false);
        policy.enforce_percent = 100;
        assert_eq!(header(&policy, 99)["enforce"], true);
        policy.mode = Mode::Shadow;
        assert_eq!(header(&policy, 0)["enforce"], false);
    }

    #[test]
    fn split_only_when_requested_and_only_across_reviewed_router_origins() {
        use crate::config::Rules;
        let model = "kimi-k3.1-pro";
        let mut doc: Value = serde_json::from_str(include_str!(
            "../../../../configs/backend-bindings.loopback.json"
        ))
        .unwrap();
        let origins = ["http://127.0.0.1:18101", "http://127.0.0.1:18102"];
        doc["model_routes"][model] = json!(origins);
        let mut rules: Rules = serde_json::from_value(doc).unwrap();
        rules.validate().unwrap();
        let routes = |r: &Rules| {
            (0..100)
                .map(|i| {
                    let id = format!("id-{i}");
                    let key = r.backend_bindings[model].route_key(None, &id);
                    r.route(model, key, "").to_owned()
                })
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(routes(&rules).len(), 1);
        rules
            .backend_bindings
            .get_mut(model)
            .unwrap()
            .route_by_request = true;
        rules.validate().unwrap();
        assert_eq!(routes(&rules), BTreeSet::from(origins.map(String::from)));
        rules.model_routes[model] = json!([origins[0], origins[0]]);
        assert!(rules.validate().is_err());
        rules.model_routes[model] = json!(origins);
        rules
            .backend_bindings
            .get_mut(model)
            .unwrap()
            .prefill_admission
            .insert(
                "http://127.0.0.1:18103".into(),
                serde_json::from_value(
                    json!({"hardware":"B300","unc_tps_per_rank":100,"block_size":16}),
                )
                .unwrap(),
            );
        assert!(rules.validate().is_err());
    }

    #[test]
    fn reject_invalid_policy_before_install() {
        for (name, v) in [
            ("block_size", json!(0)),
            ("enforce_percent", json!(101)),
            ("unc_tps_per_rank", json!(0)),
            ("unc_bounds", json!([1, 1, 2])),
            ("max_wait_s", json!(0)),
            ("mode", json!("enabled")),
            ("max_wait", json!(17)),
        ] {
            let mut item = json!({"hardware":"B300","unc_tps_per_rank":40000,"block_size":16});
            item[name] = v;
            assert!(
                !serde_json::from_value::<Policy>(item).is_ok_and(|p| p.validate().is_ok()),
                "{name}"
            );
        }
    }

    #[test]
    fn count_dp_suffix_once_and_unqualified_dcp_once_per_instance() {
        let data = br#"{"workers":[
            {"worker_type":"prefill","url":"http://dcp-a:1","is_healthy":true},
            {"worker_type":"prefill","url":"http://dcp-b:1","is_healthy":true},
            {"worker_type":"prefill","url":"http://dp:1@0","is_healthy":true},
            {"worker_type":"prefill","url":"http://dp:1@1","is_healthy":true},
            {"worker_type":"prefill","url":"http://dp:1@1","is_healthy":true},
            {"worker_type":"prefill","url":"http://dp:1@2","is_healthy":false},
            {"worker_type":"decode","url":"http://d:1","is_healthy":true}
        ]}"#;
        let ranks = workers(data).unwrap();
        assert_eq!(ranks.len(), 4);
        assert!(ranks.contains("http://dcp-a:1@0"));
        assert!(ranks.contains("http://dp:1@1"));
    }

    #[test]
    fn only_registered_dynamo_prefill_ranks() {
        let data=br#"dynamo_component_router_worker_registered{router_worker_id="7",dp_rank="0",worker_type="prefill"} 1
dynamo_component_router_worker_registered{worker_type="prefill",dp_rank="0",router_worker_id="7"} 1
dynamo_component_router_worker_registered{worker_type="prefill",dp_rank="1",router_worker_id="7"} 1.0
dynamo_component_router_worker_registered{worker_type="prefill",dp_rank="1",router_worker_id="9"} 0
dynamo_component_router_worker_registered{worker_type="decode",router_worker_id="1"} 1"#;
        assert_eq!(
            registered(data).unwrap(),
            BTreeSet::from(["7@0".into(), "7@1".into()])
        );
    }
}

#[cfg(test)]
mod estimate_tests {
    use super::*;
    #[test]
    fn budget_is_optional_bounded_and_roundtrips() {
        let mut v=json!({"hardware":"B300","unc_tps_per_rank":27154,"block_size":512,"mode":"enforce"});
        let parse=|v:&Value| serde_json::from_value::<Policy>(v.clone()).unwrap();
        let emit=|v:&Value| {
            let prepared=parse(v).encode(BTreeSet::from(["p1".to_string()])).unwrap();
            for h in [&prepared.enforce, &prepared.shadow] {
                let m:Value=serde_json::from_slice(h.as_bytes()).unwrap();
                assert_eq!(m.get("estimate"),v.get("estimate"));
                assert_eq!(m["max_wait_s"],60);
            }
        };
        emit(&v);
        v["estimate"]=json!({"concurrency":64,"lookup_concurrency":16,"timeout_ms":1000});
        parse(&v).validate().unwrap();
        emit(&v);
        for (name,n) in [("concurrency",0),("lookup_concurrency",65),("timeout_ms",0),("timeout_ms",2001)] {
           let mut a=v.clone(); a["estimate"][name]=json!(n);
           assert!(parse(&a).validate().is_err());
        }
    }
}
