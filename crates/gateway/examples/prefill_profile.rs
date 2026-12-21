//! Explicit operator tool for an isolated Shim route. Does not modify rules.
use futures_util::{StreamExt, stream};
use reqwest::{Client, redirect::Policy};
use serde_json::{Value, json};
use std::{
    env,
    error::Error,
    time::{Duration, Instant},
};
use tokmo_gateway::config::prefill::discover;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn unc(response: &Value) -> Result<u64> {
    let usage = &response["usage"];
    let n = usage["prompt_tokens"]
        .as_u64()
        .ok_or("missing prompt_tokens")?;
    let hits = usage["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| usage["cached_tokens"].as_u64())
        .ok_or("missing cached_tokens; cannot measure UNC")?;
    Ok(n.checked_sub(hits)
        .filter(|&u| u > 0)
        .ok_or("invalid or fully cached sample")?)
}

async fn request(client: &Client, url: &str, model: &str, text: &str) -> Result<u64> {
    let prompt = format!("{} {text}", uuid::Uuid::new_v4());
    let mut req = client.post(url).json(&json!({
        "model": model, "max_tokens": 1, "stream": false,
        "messages": [{"role":"user", "content":prompt}]
    }));
    if let Ok(key) = env::var("SHIM_PROFILE_API_KEY") {
        req = req.bearer_auth(key);
    }
    unc(&req.send().await?.error_for_status()?.json().await?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if !(3..=4).contains(&args.len()) {
        return Err(
            "usage: prefill_profile SHIM_BASE MODEL ROUTER_BASE [seconds_per_stage]".into(),
        );
    }
    let url = format!("{}/v1/chat/completions", args[0].trim_end_matches('/'));
    let (model, origin) = (&args[1], &args[2]);
    let seconds = args
        .get(3)
        .map(|s| s.parse::<u64>())
        .transpose()?
        .unwrap_or(60);
    if !(1..=60).contains(&seconds) {
        return Err("seconds_per_stage must be 1..60".into());
    }
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(60))
        .build()?;
    let inventory = discover(&client, origin)
        .await
        .filter(|r| (1..=32).contains(&r.len()))
        .ok_or("expected 1..32 Prefill ranks")?;
    let ranks = inventory.len();
    let text = " test".repeat(16384);
    tokio::time::timeout(Duration::from_secs(180), async {
        let mut rates = Vec::new();
        for concurrency in [2 * ranks, 4 * ranks] {
            let start = Instant::now();
            let mut requests = stream::repeat_with(|| ())
                .take_while(|_| std::future::ready(start.elapsed() < Duration::from_secs(seconds)))
                .map(|_| request(&client, &url, model, &text))
                .buffer_unordered(concurrency);
            let (mut total, mut count) = (0u64, 0usize);
            while let Some(sample) = requests.next().await {
                total += sample?;
                count += 1;
            }
            let rate = total as f64 / start.elapsed().as_secs_f64() / ranks as f64;
            eprintln!(
                "ranks={ranks} concurrency={concurrency} samples={count} UNC/s/rank={rate:.0}"
            );
            if count < concurrency || rate < 1. || rate > u32::MAX as f64 {
                return Err("insufficient valid samples".into());
            }
            rates.push(rate);
        }
        if discover(&client, origin).await.as_ref() != Some(&inventory) {
            return Err("Prefill ranks changed during profile".into());
        }
        if (rates[0] - rates[1]).abs() > 0.15 * rates[0] {
            eprintln!("warning: rates differ by >15%; verify saturation before enforcing");
        }
        let best = rates[0].max(rates[1]).round() as u32;
        println!("{}", json!({"unc_tps_per_rank": best}));
        Ok(())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_measured_cache_counts() {
        let mut sample = json!({"usage":{"prompt_tokens":12000}});
        assert!(unc(&sample).is_err());
        sample["usage"]["prompt_tokens_details"] = json!({"cached_tokens":2000});
        assert_eq!(unc(&sample).unwrap(), 10000);
        sample["usage"]["prompt_tokens_details"]["cached_tokens"] = json!(12001);
        assert!(unc(&sample).is_err());
    }
}
